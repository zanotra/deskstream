//! Configuration, status and command lines for the Windows service and its worker.

use std::path::PathBuf;

use crate::control::pipe_policy::validate_sid;

/// Windows Service name registered with the Service Control Manager.
pub const SERVICE_NAME: &str = "DeskstreamHost";
/// Display name shown in `services.msc`.
pub const SERVICE_DISPLAY_NAME: &str = "DeskStream Host";
/// Service description stored in SCM.
pub const SERVICE_DESCRIPTION: &str = "Streams this computer's display, sound, and input to paired DeskStream clients, including across UAC prompts, lock screens, and sign-in screens.";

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
fn quote_windows_arg(arg: &str) -> Result<String, String> {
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

/// The program an SCM command line runs: its first argument, quoted or not.
pub fn program(binary_path: &str) -> Option<PathBuf> {
    let path = binary_path.trim_start();
    let program = match path.strip_prefix('"') {
        Some(rest) => rest.split_once('"')?.0,
        None => path.split_whitespace().next()?,
    };
    (!program.is_empty()).then(|| PathBuf::from(program))
}

/// The account an SCM command line lets open the worker's control pipe, as `command_line` writes
/// it. A SID has no spaces, so it is one word.
pub fn owner_sid(binary_path: &str) -> Option<&str> {
    let mut words = binary_path.split_whitespace();
    words.find(|word| *word == "--owner-sid")?;
    words.next()
}

/// Builds the `lpBinaryPathName` command line stored in SCM for `DeskstreamHost`.
pub fn service_binary_path(config: &ServiceConfig) -> Result<String, String> {
    command_line(config, &["service", "run"])
}

/// Builds the command line passed to `CreateProcessAsUserW` for the active-session SYSTEM worker.
pub fn worker_command_line(config: &ServiceConfig, stop_event: &str) -> Result<String, String> {
    command_line(config, &["--service-worker", "--stop-event", stop_event])
}

fn command_line(config: &ServiceConfig, mode: &[&str]) -> Result<String, String> {
    let mut args = vec![
        path_arg(&config.exe, "executable path")?,
        "--data-dir".to_owned(),
        path_arg(&config.data_dir, "data directory")?,
        "host".to_owned(),
    ];
    args.extend(mode.iter().map(|arg| (*arg).to_owned()));
    args.extend(["--port".to_owned(), config.port.to_string()]);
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(program(&service_cmd), Some(config.exe.clone()));
        assert_eq!(
            program(r"C:\deskstream\deskstream.exe host service run"),
            Some(PathBuf::from(r"C:\deskstream\deskstream.exe"))
        );
        assert_eq!(program(r#""C:\unterminated"#), None);
        assert_eq!(program(""), None);
        assert_eq!(owner_sid(&service_cmd), Some("S-1-5-21-1-2-3-1001"));
        assert_eq!(
            owner_sid(r"C:\deskstream\deskstream.exe host service run"),
            None
        );
        assert_eq!(
            service_cmd,
            r#""C:\Program Files\deskstream\deskstream.exe" --data-dir "C:\Users\Jane Doe\AppData\Roaming\zanotra\deskstream\data" host service run --port 7420 --owner-sid S-1-5-21-1-2-3-1001 --name "Studio PC" --bitrate-mbps 150"#
        );

        assert_eq!(stop_event_sddl(), "O:S-1-5-18D:P(A;;GA;;;S-1-5-18)");
        let event = stop_event_name(4242, 7);
        assert_eq!(event, r"Global\deskstream-worker-stop-4242-7");
        let worker_cmd = worker_command_line(&config, &event).unwrap();
        assert_eq!(
            worker_cmd,
            r#""C:\Program Files\deskstream\deskstream.exe" --data-dir "C:\Users\Jane Doe\AppData\Roaming\zanotra\deskstream\data" host --service-worker --stop-event Global\deskstream-worker-stop-4242-7 --port 7420 --owner-sid S-1-5-21-1-2-3-1001 --name "Studio PC" --bitrate-mbps 150"#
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
