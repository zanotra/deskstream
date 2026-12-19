//! Platform-independent logic for the Windows Service host (`DeskstreamHost`):
//! CLI subcommands, Windows command-line quoting, SID validation, named-pipe SDDL and ownership
//! rules, desktop-switch heuristics, and the Session 0 active-console-session supervisor state
//! machine. Win32 SCM and token calls live in `win::service` and `win::desktop`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};

/// Windows Service name registered with the Service Control Manager.
pub const SERVICE_NAME: &str = "DeskstreamHost";
/// Display name shown in `services.msc`.
pub const SERVICE_DISPLAY_NAME: &str = "deskstream Host";
/// Service description stored in SCM.
pub const SERVICE_DESCRIPTION: &str = "Streams this computer's display, sound, and input to paired deskstream clients, including across UAC prompts, lock screens, and sign-in screens.";

/// Well-known string SID of `NT AUTHORITY\SYSTEM`.
pub const SYSTEM_SID: &str = "S-1-5-18";

/// Sentinel returned by `WTSGetActiveConsoleSessionId` when no physical console session is active.
pub const INVALID_SESSION_ID: u32 = 0xFFFF_FFFF;

/// How often the input thread checks whether Windows switched the active input desktop when no
/// failure or capture desktop-switch notification has triggered a check yet.
pub const INPUT_DESKTOP_CHECK_INTERVAL: Duration = Duration::from_millis(250);

/// How often the Session 0 supervisor re-checks `WTSGetActiveConsoleSessionId` as a fallback
/// beside `SERVICE_CONTROL_SESSIONCHANGE` notifications.
pub const SUPERVISOR_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Initial delay before restarting a worker that exited unexpectedly in the same console session.
pub const WORKER_RESTART_INITIAL_BACKOFF: Duration = Duration::from_secs(1);

/// Maximum delay between unexpected worker restarts.
pub const WORKER_RESTART_MAX_BACKOFF: Duration = Duration::from_secs(15);

/// How long a worker must stay up before its restart backoff resets.
pub const WORKER_HEALTHY_UPTIME: Duration = Duration::from_secs(30);

/// Arguments for `deskstream host service`.
#[derive(Debug, Args)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub command: ServiceCommand,
}

/// Subcommands under `deskstream host service`.
#[derive(Debug, Subcommand)]
pub enum ServiceCommand {
    /// Install (or update) the DeskstreamHost Windows Service. Requires Administrator.
    Install {
        /// UDP port to listen on. Defaults to the host's --port option (7420).
        #[arg(long)]
        port: Option<u16>,
        /// Name shown to clients. Defaults to the computer's name.
        #[arg(long)]
        name: Option<String>,
        /// Video bitrate cap in megabits per second.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
        bitrate_mbps: Option<u32>,
        /// Windows SID of the user allowed to control the service over its named pipe.
        /// Defaults to the account running `install`.
        #[arg(long, value_name = "SID")]
        owner_sid: Option<String>,
    },
    /// Stop and remove the DeskstreamHost Windows Service. Requires Administrator.
    Uninstall,
    /// Start the DeskstreamHost Windows Service. Requires Administrator.
    Start,
    /// Stop the DeskstreamHost Windows Service. Requires Administrator.
    Stop,
    /// Print the DeskstreamHost Windows Service status.
    Status,
    /// Run as the Windows Service Control Manager process (started by Windows, not directly).
    Run {
        /// UDP port to listen on.
        #[arg(long)]
        port: Option<u16>,
        /// Name shown to clients.
        #[arg(long)]
        name: Option<String>,
        /// Video bitrate cap in megabits per second.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
        bitrate_mbps: Option<u32>,
        /// Windows SID of the owning user for the control pipe.
        #[arg(long, value_name = "SID")]
        owner_sid: Option<String>,
    },
}

/// Configuration recorded in the SCM binary path and forwarded to the active-session worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceConfig {
    /// Absolute path to `deskstream.exe`.
    pub exe: PathBuf,
    /// Absolute data directory root (the same root `--data-dir` takes; host files live in
    /// `<data_dir>\host`).
    pub data_dir: PathBuf,
    /// SID of the installing user who may open the control pipe beside `SYSTEM`.
    pub owner_sid: Option<String>,
    /// UDP port to listen on.
    pub port: u16,
    /// Optional advertised host name.
    pub name: Option<String>,
    /// Optional video bitrate cap in megabits per second.
    pub bitrate_mbps: Option<u32>,
}

/// Reported SCM state of the `DeskstreamHost` service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    NotInstalled,
    Stopped,
    StartPending,
    StopPending,
    Running,
    ContinuePending,
    PausePending,
    Paused,
    Unknown(u32),
}

impl ServiceState {
    /// Maps a Win32 `SERVICE_STATUS_CURRENT_STATE` numeric value to [`ServiceState`].
    pub fn from_win32(code: u32) -> Self {
        match code {
            1 => Self::Stopped,
            2 => Self::StartPending,
            3 => Self::StopPending,
            4 => Self::Running,
            5 => Self::ContinuePending,
            6 => Self::PausePending,
            7 => Self::Paused,
            other => Self::Unknown(other),
        }
    }

    /// Whether the service is currently running or starting and will hold the host port and pipe.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::StartPending)
    }

    /// Short human-readable label for CLI output.
    pub fn label(self) -> &'static str {
        match self {
            Self::NotInstalled => "not installed",
            Self::Stopped => "stopped",
            Self::StartPending => "starting",
            Self::StopPending => "stopping",
            Self::Running => "running",
            Self::ContinuePending => "resuming",
            Self::PausePending => "pausing",
            Self::Paused => "paused",
            Self::Unknown(_) => "unknown",
        }
    }

    /// Clear conflict message shown when the desktop app or foreground CLI tries to start hosting
    /// while the Windows Service already owns hosting on this machine.
    pub fn conflict_message(self) -> Option<String> {
        if self.is_active() {
            Some(format!(
                "the {SERVICE_NAME} Windows service is already {}; stop it with \
                 `deskstream host service stop` (as Administrator) before starting another host",
                self.label()
            ))
        } else {
            None
        }
    }
}

/// Validates a canonical Windows string SID (for example `S-1-5-18` or `S-1-5-21-...-1001`).
/// Rejects empty, malformed, or SDDL-metacharacter input before it reaches a pipe name or SDDL.
pub fn validate_sid(sid: &str) -> Result<(), String> {
    if sid.len() > 184 {
        return Err("Windows SID is too long".to_owned());
    }
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return Err(format!("invalid Windows SID {sid:?}: must start with S-1-"));
    };
    let parts: Vec<&str> = rest.split('-').collect();
    if parts.len() < 2 {
        return Err(format!(
            "invalid Windows SID {sid:?}: missing sub-authority"
        ));
    }
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "invalid Windows SID {sid:?}: components must be decimal integers"
            ));
        }
        part.parse::<u64>()
            .map_err(|_| format!("invalid Windows SID {sid:?}: component out of range"))?;
    }
    Ok(())
}

/// Named pipe path for a host owned by `sid`: `\\.\pipe\deskstream-host-<SID>`.
pub fn pipe_name_for_sid(sid: &str) -> String {
    format!(r"\\.\pipe\deskstream-host-{sid}")
}

/// Builds a protected SDDL security descriptor for the control pipe.
///
/// The owner is always `owner_sid` (so an Administrator's token does not default ownership to the
/// Administrators group). The DACL grants full access only to `owner_sid` and, when set and
/// distinct, `allowed_user_sid` (used when the SYSTEM service creates the pipe on behalf of the
/// owning user).
pub fn pipe_sddl(owner_sid: &str, allowed_user_sid: Option<&str>) -> Result<String, String> {
    validate_sid(owner_sid)?;
    if let Some(user_sid) = allowed_user_sid {
        validate_sid(user_sid)?;
        if user_sid != owner_sid {
            return Ok(format!(
                "O:{owner_sid}D:P(A;;GA;;;{owner_sid})(A;;GA;;;{user_sid})"
            ));
        }
    }
    Ok(format!("O:{owner_sid}D:P(A;;GA;;;{owner_sid})"))
}

/// Returns whether `actual_owner` is a legitimate owner of the control pipe for `expected_user`
/// when queried by `current_user`.
///
/// Both the owning user themselves and `NT AUTHORITY\SYSTEM` (the Windows Service) are trusted;
/// any other local account is rejected as an impostor.
pub fn is_trusted_pipe_owner(actual_owner: &str, expected_user: &str, current_user: &str) -> bool {
    actual_owner == current_user || actual_owner == expected_user || actual_owner == SYSTEM_SID
}

/// Global kernel event name used by the Session 0 supervisor to signal a worker to shut down
/// cleanly.
pub fn stop_event_name(supervisor_pid: u32, generation: u64) -> String {
    format!(r"Global\deskstream-worker-stop-{supervisor_pid}-{generation}")
}

/// Protected SDDL for the worker stop event: owned by and accessible only to `NT AUTHORITY\SYSTEM`.
pub fn stop_event_sddl() -> &'static str {
    "O:S-1-5-18D:P(A;;GA;;;S-1-5-18)"
}

/// Quotes one argument for Windows `CommandLineToArgvW` / MSVCRT command-line parsing.
/// Rejects NUL, CR, and LF so service command lines cannot be split or truncated.
pub fn quote_windows_arg(arg: &str) -> Result<String, String> {
    if arg.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
        return Err("command-line arguments cannot contain NUL or newline characters".to_owned());
    }
    if !arg.is_empty() && !arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"')) {
        return Ok(arg.to_owned());
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // Every backslash preceding an embedded quote must be doubled, plus one to escape
                // the quote itself.
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    // Trailing backslashes immediately before the closing quote must be doubled so they do not
    // escape the closing quote.
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    Ok(out)
}

fn join_windows_command_line(args: &[String]) -> Result<String, String> {
    let mut parts = Vec::with_capacity(args.len());
    for arg in args {
        parts.push(quote_windows_arg(arg)?);
    }
    Ok(parts.join(" "))
}

fn path_arg(path: &std::path::Path, label: &str) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{label} is not valid UTF-8: {}", path.display()))
}

/// Builds the `lpBinaryPathName` command line stored in SCM for `DeskstreamHost`.
pub fn service_binary_path(config: &ServiceConfig) -> Result<String, String> {
    let mut args = vec![
        path_arg(&config.exe, "executable path")?,
        "--data-dir".to_owned(),
        path_arg(&config.data_dir, "data directory")?,
        "host".to_owned(),
        "service".to_owned(),
        "run".to_owned(),
        "--port".to_owned(),
        config.port.to_string(),
    ];
    if let Some(owner_sid) = &config.owner_sid {
        validate_sid(owner_sid)?;
        args.push("--owner-sid".to_owned());
        args.push(owner_sid.clone());
    }
    if let Some(name) = &config.name {
        args.push("--name".to_owned());
        args.push(name.clone());
    }
    if let Some(bitrate) = config.bitrate_mbps {
        args.push("--bitrate-mbps".to_owned());
        args.push(bitrate.to_string());
    }
    join_windows_command_line(&args)
}

/// Builds the command line passed to `CreateProcessAsUserW` for the active-session SYSTEM worker.
pub fn worker_command_line(config: &ServiceConfig, stop_event: &str) -> Result<String, String> {
    let mut args = vec![
        path_arg(&config.exe, "executable path")?,
        "--data-dir".to_owned(),
        path_arg(&config.data_dir, "data directory")?,
        "host".to_owned(),
        "--service-worker".to_owned(),
        "--stop-event".to_owned(),
        stop_event.to_owned(),
        "--port".to_owned(),
        config.port.to_string(),
    ];
    if let Some(owner_sid) = &config.owner_sid {
        validate_sid(owner_sid)?;
        args.push("--owner-sid".to_owned());
        args.push(owner_sid.clone());
    }
    if let Some(name) = &config.name {
        args.push("--name".to_owned());
        args.push(name.clone());
    }
    if let Some(bitrate) = config.bitrate_mbps {
        args.push("--bitrate-mbps".to_owned());
        args.push(bitrate.to_string());
    }
    join_windows_command_line(&args)
}

/// Whether a thread currently attached to `current` should call `SetThreadDesktop` to switch to
/// `target`. Compares desktop names case-insensitively and switches conservatively when either
/// name could not be queried.
pub fn should_switch_desktop(current: Option<&str>, target: Option<&str>) -> bool {
    match (current, target) {
        (Some(cur), Some(tgt)) => !cur.eq_ignore_ascii_case(tgt),
        _ => true,
    }
}

/// Whether the input thread should re-check `OpenInputDesktop` before calling `SendInput`.
pub fn should_check_input_desktop(seen_epoch: u64, current_epoch: u64, elapsed: Duration) -> bool {
    seen_epoch != current_epoch || elapsed >= INPUT_DESKTOP_CHECK_INTERVAL
}

/// Normalizes the raw value from `WTSGetActiveConsoleSessionId`.
/// Session 0 has no interactive desktop, and `0xFFFF_FFFF` means no console session is attached.
pub fn normalize_console_session(raw: u32) -> Option<u32> {
    if raw == 0 || raw == INVALID_SESSION_ID {
        None
    } else {
        Some(raw)
    }
}

/// Pure decision returned by [`Supervisor::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupervisorAction {
    /// Terminate the currently running worker before taking any further action.
    StopWorker,
    /// Launch a SYSTEM worker process in the given active console session ID.
    SpawnWorker(u32),
    /// Wait for either an SCM event, worker exit, or this timeout to elapse.
    Wait(Duration),
}

/// Pure state machine tracking the active console session, the currently running worker's session,
/// and bounded restart backoff on unexpected worker exits.
#[derive(Debug)]
pub struct Supervisor {
    worker: Option<WorkerRecord>,
    backoff: Option<Backoff>,
}

#[derive(Clone, Copy, Debug)]
struct WorkerRecord {
    session_id: u32,
    started_at: Instant,
}

#[derive(Clone, Copy, Debug)]
struct Backoff {
    session_id: u32,
    delay: Duration,
    ready_at: Instant,
}

impl Default for Supervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl Supervisor {
    pub fn new() -> Self {
        Self {
            worker: None,
            backoff: None,
        }
    }

    /// Records that a worker was successfully spawned in `session_id` at `now`.
    pub fn note_spawned(&mut self, session_id: u32, now: Instant) {
        self.worker = Some(WorkerRecord {
            session_id,
            started_at: now,
        });
    }

    /// Records that a worker failed to launch in `session_id` at `now`, advancing restart backoff.
    pub fn note_spawn_failed(&mut self, session_id: u32, now: Instant) {
        self.worker = None;
        self.advance_backoff(session_id, now);
    }

    /// Records that the supervisor intentionally stopped the worker (for example on session
    /// switch or console disconnect). Clears backoff so the new session launches immediately.
    pub fn note_stopped(&mut self) {
        self.worker = None;
        self.backoff = None;
    }

    /// Records that the active worker exited on its own at `now`.
    pub fn note_exited(&mut self, now: Instant) {
        let Some(worker) = self.worker.take() else {
            return;
        };
        if now.saturating_duration_since(worker.started_at) >= WORKER_HEALTHY_UPTIME {
            // The worker was healthy for a sustained period; start from the minimum retry delay.
            self.backoff = Some(Backoff {
                session_id: worker.session_id,
                delay: WORKER_RESTART_INITIAL_BACKOFF,
                ready_at: now + WORKER_RESTART_INITIAL_BACKOFF,
            });
        } else {
            self.advance_backoff(worker.session_id, now);
        }
    }

    fn advance_backoff(&mut self, session_id: u32, now: Instant) {
        let next_delay = match self.backoff {
            Some(prev) if prev.session_id == session_id => {
                prev.delay.saturating_mul(2).min(WORKER_RESTART_MAX_BACKOFF)
            }
            _ => WORKER_RESTART_INITIAL_BACKOFF,
        };
        self.backoff = Some(Backoff {
            session_id,
            delay: next_delay,
            ready_at: now + next_delay,
        });
    }

    /// Decides the next supervisor action given the current `active_session` and timestamp `now`.
    pub fn step(&mut self, active_session: Option<u32>, now: Instant) -> SupervisorAction {
        match (self.worker, active_session) {
            (Some(worker), Some(active)) if worker.session_id == active => {
                // Worker is running in the active console session; clear stale backoff once healthy.
                if now.saturating_duration_since(worker.started_at) >= WORKER_HEALTHY_UPTIME {
                    self.backoff = None;
                }
                SupervisorAction::Wait(SUPERVISOR_POLL_INTERVAL)
            }
            (Some(_), _) => {
                // Active session changed or disconnected; stop the old worker first.
                SupervisorAction::StopWorker
            }
            (None, None) => {
                // No active console session yet; clear session-bound backoff and wait.
                self.backoff = None;
                SupervisorAction::Wait(SUPERVISOR_POLL_INTERVAL)
            }
            (None, Some(active)) => {
                if let Some(backoff) = self.backoff {
                    if backoff.session_id == active && now < backoff.ready_at {
                        let remaining = backoff.ready_at.saturating_duration_since(now);
                        return SupervisorAction::Wait(remaining.min(SUPERVISOR_POLL_INTERVAL));
                    }
                    if backoff.session_id != active {
                        // A brand-new session should not inherit a previous session's backoff.
                        self.backoff = None;
                    }
                }
                SupervisorAction::SpawnWorker(active)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Debug, Parser)]
    struct TestServiceCli {
        #[command(flatten)]
        args: ServiceArgs,
    }

    #[test]
    fn service_subcommands_parse_all_variants() {
        let parsed = TestServiceCli::try_parse_from([
            "service",
            "install",
            "--port",
            "9000",
            "--name",
            "Workstation",
            "--bitrate-mbps",
            "120",
            "--owner-sid",
            "S-1-5-21-100-200-300-1001",
        ])
        .unwrap();
        assert!(matches!(
            parsed.args.command,
            ServiceCommand::Install {
                port: Some(9000),
                name: Some(name),
                bitrate_mbps: Some(120),
                owner_sid: Some(sid),
            } if name == "Workstation" && sid == "S-1-5-21-100-200-300-1001"
        ));

        for (argv, check) in [
            (
                vec!["service", "uninstall"],
                matches_variant as fn(&ServiceCommand) -> bool,
            ),
            (vec!["service", "start"], |c| {
                matches!(c, ServiceCommand::Start)
            }),
            (vec!["service", "stop"], |c| {
                matches!(c, ServiceCommand::Stop)
            }),
            (vec!["service", "status"], |c| {
                matches!(c, ServiceCommand::Status)
            }),
            (vec!["service", "run", "--port", "7420"], |c| {
                matches!(
                    c,
                    ServiceCommand::Run {
                        port: Some(7420),
                        ..
                    }
                )
            }),
        ] {
            let parsed = TestServiceCli::try_parse_from(argv).unwrap();
            assert!(check(&parsed.args.command));
        }

        fn matches_variant(c: &ServiceCommand) -> bool {
            matches!(c, ServiceCommand::Uninstall)
        }
    }

    #[test]
    fn sid_validation_accepts_standard_sids_and_rejects_injection() {
        assert!(validate_sid(SYSTEM_SID).is_ok());
        assert!(validate_sid("S-1-5-21-3623811015-3361044348-30300820-1013").is_ok());
        assert!(validate_sid("S-1-5-32-544").is_ok());

        for bad in [
            "",
            "S-2-5-18",
            "S-1-5",
            "S-1-5-",
            "S-1-5-18)(A;;GA;;;WD",
            "S-1-5-18;bad",
            "SY",
            "S-1-5-abc",
            "../evil",
        ] {
            assert!(validate_sid(bad).is_err(), "expected {bad:?} to fail");
        }
    }

    #[test]
    fn pipe_sddl_grants_system_and_owner_only() {
        let user = "S-1-5-21-1-2-3-1001";
        assert_eq!(
            pipe_sddl(user, None).unwrap(),
            "O:S-1-5-21-1-2-3-1001D:P(A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
        assert_eq!(
            pipe_sddl(SYSTEM_SID, Some(user)).unwrap(),
            "O:S-1-5-18D:P(A;;GA;;;S-1-5-18)(A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
        // Deduplicates when owner and allowed user are the same SID.
        assert_eq!(
            pipe_sddl(SYSTEM_SID, Some(SYSTEM_SID)).unwrap(),
            "O:S-1-5-18D:P(A;;GA;;;S-1-5-18)"
        );
        // Rejects SDDL injection in either parameter.
        assert!(pipe_sddl(SYSTEM_SID, Some("S-1-5-18)(A;;GA;;;WD")).is_err());
    }

    #[test]
    fn pipe_owner_trust_accepts_owner_and_system_but_rejects_third_accounts() {
        let alice = "S-1-5-21-1-2-3-1001";
        let mallory = "S-1-5-21-1-2-3-1009";
        // Alice talking to her own host or the SYSTEM service.
        assert!(is_trusted_pipe_owner(alice, alice, alice));
        assert!(is_trusted_pipe_owner(SYSTEM_SID, alice, alice));
        assert!(!is_trusted_pipe_owner(mallory, alice, alice));

        // SYSTEM checking Alice's pipe when binding.
        assert!(is_trusted_pipe_owner(SYSTEM_SID, alice, SYSTEM_SID));
        assert!(is_trusted_pipe_owner(alice, alice, SYSTEM_SID));
        assert!(!is_trusted_pipe_owner(mallory, alice, SYSTEM_SID));
    }

    #[test]
    fn quote_windows_arg_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_windows_arg("plain").unwrap(), "plain");
        assert_eq!(quote_windows_arg("").unwrap(), r#""""#);
        assert_eq!(
            quote_windows_arg(r"C:\Program Files\deskstream.exe").unwrap(),
            r#""C:\Program Files\deskstream.exe""#
        );
        assert_eq!(
            quote_windows_arg(r"C:\My Data\").unwrap(),
            r#""C:\My Data\\""#
        );
        assert_eq!(
            quote_windows_arg(r#"My "Gaming" PC"#).unwrap(),
            r#""My \"Gaming\" PC""#
        );
        assert_eq!(quote_windows_arg(r#"a\"b"#).unwrap(), r#""a\\\"b""#);
        assert!(quote_windows_arg("line1\nline2").is_err());
        assert!(quote_windows_arg("bad\0arg").is_err());
    }

    #[test]
    fn service_and_worker_command_lines_quote_paths_and_options() {
        let config = ServiceConfig {
            exe: PathBuf::from(r"C:\Program Files\deskstream\deskstream.exe"),
            data_dir: PathBuf::from(r"C:\Users\Jane Doe\AppData\Roaming\zanotra\deskstream\data"),
            owner_sid: Some("S-1-5-21-1-2-3-1001".to_owned()),
            port: 7420,
            name: Some("Studio PC".to_owned()),
            bitrate_mbps: Some(150),
        };
        let service_cmd = service_binary_path(&config).unwrap();
        assert_eq!(
            service_cmd,
            r#""C:\Program Files\deskstream\deskstream.exe" --data-dir "C:\Users\Jane Doe\AppData\Roaming\zanotra\deskstream\data" host service run --port 7420 --owner-sid S-1-5-21-1-2-3-1001 --name "Studio PC" --bitrate-mbps 150"#
        );

        let event = stop_event_name(4242, 7);
        assert_eq!(event, r"Global\deskstream-worker-stop-4242-7");
        let worker_cmd = worker_command_line(&config, &event).unwrap();
        assert_eq!(
            worker_cmd,
            r#""C:\Program Files\deskstream\deskstream.exe" --data-dir "C:\Users\Jane Doe\AppData\Roaming\zanotra\deskstream\data" host --service-worker --stop-event Global\deskstream-worker-stop-4242-7 --port 7420 --owner-sid S-1-5-21-1-2-3-1001 --name "Studio PC" --bitrate-mbps 150"#
        );
    }

    #[test]
    fn desktop_switch_helpers_compare_names_and_epochs() {
        assert!(!should_switch_desktop(Some("Default"), Some("Default")));
        assert!(!should_switch_desktop(Some("default"), Some("DEFAULT")));
        assert!(should_switch_desktop(Some("Default"), Some("Winlogon")));
        assert!(should_switch_desktop(Some("Winlogon"), Some("Default")));
        assert!(should_switch_desktop(None, Some("Default")));
        assert!(should_switch_desktop(Some("Default"), None));

        assert!(!should_check_input_desktop(
            3,
            3,
            Duration::from_millis(100)
        ));
        assert!(should_check_input_desktop(3, 4, Duration::from_millis(1)));
        assert!(should_check_input_desktop(
            3,
            3,
            INPUT_DESKTOP_CHECK_INTERVAL
        ));
    }

    #[test]
    fn supervisor_tracks_sessions_switches_and_restart_backoff() {
        assert_eq!(normalize_console_session(0), None);
        assert_eq!(normalize_console_session(INVALID_SESSION_ID), None);
        assert_eq!(normalize_console_session(1), Some(1));

        let t0 = Instant::now();
        let mut sup = Supervisor::new();

        // No console session yet: wait.
        assert_eq!(
            sup.step(None, t0),
            SupervisorAction::Wait(SUPERVISOR_POLL_INTERVAL)
        );

        // Session 1 becomes active (e.g. Winlogon sign-in screen): spawn immediately.
        assert_eq!(sup.step(Some(1), t0), SupervisorAction::SpawnWorker(1));
        sup.note_spawned(1, t0);
        assert_eq!(
            sup.step(Some(1), t0 + Duration::from_millis(500)),
            SupervisorAction::Wait(SUPERVISOR_POLL_INTERVAL)
        );

        // Fast User Switching moves console to session 2: stop old worker, then spawn in 2.
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(sup.step(Some(2), t1), SupervisorAction::StopWorker);
        sup.note_stopped();
        assert_eq!(sup.step(Some(2), t1), SupervisorAction::SpawnWorker(2));
        sup.note_spawned(2, t1);

        // Worker crashes quickly: backs off 1s, then 2s, then clears immediately if session changes.
        let t2 = t1 + Duration::from_secs(1);
        sup.note_exited(t2);
        assert_eq!(
            sup.step(Some(2), t2),
            SupervisorAction::Wait(WORKER_RESTART_INITIAL_BACKOFF)
        );
        let t3 = t2 + WORKER_RESTART_INITIAL_BACKOFF;
        assert_eq!(sup.step(Some(2), t3), SupervisorAction::SpawnWorker(2));
        sup.note_spawned(2, t3);

        let t4 = t3 + Duration::from_millis(200);
        sup.note_exited(t4);
        assert_eq!(
            sup.step(Some(2), t4),
            SupervisorAction::Wait(Duration::from_secs(2))
        );
        // Switching to session 3 during session 2's backoff spawns immediately.
        assert_eq!(sup.step(Some(3), t4), SupervisorAction::SpawnWorker(3));
        sup.note_spawned(3, t4);

        // After sustained uptime, a crash resets backoff back to initial 1s.
        let t5 = t4 + WORKER_HEALTHY_UPTIME + Duration::from_secs(5);
        sup.note_exited(t5);
        assert_eq!(
            sup.step(Some(3), t5),
            SupervisorAction::Wait(WORKER_RESTART_INITIAL_BACKOFF)
        );
    }

    #[test]
    fn service_state_conflict_messages_cover_active_and_inactive_states() {
        assert!(ServiceState::Running.conflict_message().is_some());
        assert!(ServiceState::StartPending.conflict_message().is_some());
        assert!(ServiceState::Stopped.conflict_message().is_none());
        assert!(ServiceState::NotInstalled.conflict_message().is_none());
        assert_eq!(ServiceState::from_win32(4), ServiceState::Running);
        assert_eq!(ServiceState::from_win32(1), ServiceState::Stopped);
        assert_eq!(ServiceState::from_win32(99), ServiceState::Unknown(99));
    }
}
