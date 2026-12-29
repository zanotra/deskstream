//! The host's command line (`deskstream host`), running the host, managing the Windows Service,
//! or sending a control command to the host already running.

use std::path::PathBuf;

use clap::{Args, Subcommand};

/// Shares this computer's screen with paired clients, or controls the running host.
#[derive(Debug, Args)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
    /// UDP port to listen on.
    #[arg(long, default_value_t = deskstream_proto::DEFAULT_PORT)]
    pub port: u16,
    /// Name shown to clients. Defaults to the computer's name.
    #[arg(long)]
    pub name: Option<String>,
    /// Video bitrate in megabits per second. Defaults to one chosen from size and frame rate.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
    pub bitrate_mbps: Option<u32>,
    /// Internal: run as the active-session SYSTEM worker spawned by the DeskstreamHost service.
    #[cfg(any(windows, test))]
    #[arg(long, hide = true, requires = "stop_event")]
    pub service_worker: bool,
    /// Internal: owning user SID for the control pipe when running as the Windows service worker.
    #[cfg(any(windows, test))]
    #[arg(long, hide = true, value_name = "SID")]
    pub owner_sid: Option<String>,
    /// Internal: global Win32 event name signaled by the Session 0 supervisor to stop this worker.
    #[cfg(any(windows, test))]
    #[arg(long, hide = true, value_name = "NAME", requires = "service_worker")]
    pub stop_event: Option<String>,
}

impl Cli {
    #[cfg(any(target_os = "macos", windows, test))]
    fn host_config(self) -> crate::engine::HostConfig {
        crate::engine::HostConfig {
            name: self.name,
            port: self.port,
            bitrate_mbps: self.bitrate_mbps,
            keep_made_displays: None,
            #[cfg(any(windows, test))]
            service_worker: self
                .stop_event
                .map(|stop_event| crate::engine::ServiceWorker {
                    owner_sid: self.owner_sid,
                    stop_event,
                }),
        }
    }

    /// Whether this invocation is a background Windows Service or service worker process that
    /// should not try to attach to a parent console window.
    pub fn is_background_service_process(&self) -> bool {
        #[cfg(windows)]
        {
            self.service_worker
                || matches!(
                    self.command,
                    Some(Command::Service(ServiceArgs {
                        command: ServiceCommand::Run { .. }
                    }))
                )
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Ask the running host to open pairing and print the PIN.
    Pair,
    /// Print the running host's status and paired clients.
    Status,
    /// Forget a paired client and end its session. Name it, or give the start of its fingerprint.
    Unpair { client: String },
    /// Say whether sessions with a paired client share the clipboard, or turn it on or off.
    Clipboard {
        client: String,
        #[arg(value_parser = ["on", "off"])]
        state: Option<String>,
    },
    /// Say whether displays made for sessions stay when they end, or turn that on or off. Kept
    /// displays stay until removed from the menu or the host quits, and are made again when it
    /// starts.
    #[cfg(target_os = "macos")]
    KeepDisplays {
        #[arg(value_parser = ["on", "off"])]
        state: Option<String>,
    },
    /// Make a display of this shape and keep it until stdin closes. The host runs this itself
    /// for each display it makes for a session.
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    MakeDisplay {
        /// <width>x<height>@<hz>, in points, with ",hidpi" for two pixels per point.
        mode: deskstream_proto::control::VirtualMode,
        #[arg(long)]
        serial: u32,
        #[arg(long)]
        name: String,
    },
    /// Install, start, stop, or inspect the DeskstreamHost Windows Service.
    #[cfg(windows)]
    Service(ServiceArgs),
    /// Encode a moving test picture without a display or a client, and write the stream and the
    /// pictures it was made from, to check the encoder.
    #[cfg(windows)]
    #[command(hide = true)]
    EncodeTest(EncodeTest),
}

#[cfg(windows)]
#[derive(Debug, Args)]
pub struct EncodeTest {
    /// hevc-444-10, hevc-444, hevc or h264.
    pub(crate) format: deskstream_proto::control::VideoFormat,
    /// The stream, Annex B.
    pub(crate) out: PathBuf,
    /// The source pictures, raw RGBA one after another, for `deskstream decode-test --reference`.
    #[arg(long)]
    pub(crate) reference: Option<PathBuf>,
    #[arg(long, default_value_t = 1920)]
    pub(crate) width: u32,
    #[arg(long, default_value_t = 1080)]
    pub(crate) height: u32,
    /// Target rate for NVENC and bitrate selection. The test runs unpaced.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=1000))]
    pub(crate) fps: u32,
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) frames: u32,
    /// The test picture's size, as the display's would be, scaled to the stream's when it
    /// differs. Defaults to the stream's.
    #[arg(long, value_parser = parse_size)]
    pub(crate) source: Option<(u32, u32)>,
    #[arg(long, value_enum, default_value_t = crate::win::Pattern::Desktop)]
    pub(crate) pattern: crate::win::Pattern,
    /// Cuts the bitrate to this percent after five eighths of the pictures and raises it again in
    /// small steps from three quarters on, as a session does on a slow link.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=99))]
    pub(crate) held_percent: Option<u32>,
}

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
    /// Stop the DeskstreamHost Windows Service if it runs, then start it, as after updating
    /// DeskStream. Refuses while it hosts a session. Requires Administrator.
    Restart {
        /// Restart even while it hosts a session, which ends the session.
        #[arg(long)]
        end_session: bool,
    },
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

/// `<width>x<height>`.
#[cfg(windows)]
fn parse_size(text: &str) -> Result<(u32, u32), String> {
    text.split_once('x')
        .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)))
        .filter(|&(width, height)| width > 0 && height > 0)
        .ok_or_else(|| format!("{text} is not <width>x<height>"))
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn run(_cli: Cli, _data_dir: Option<PathBuf>) -> anyhow::Result<()> {
    anyhow::bail!("hosting runs on macOS and Windows only")
}

#[cfg(any(target_os = "macos", windows))]
pub fn run(cli: Cli, data_dir: Option<PathBuf>) -> anyhow::Result<()> {
    use crate::control::{self, Reply, Request};

    let Some(command) = cli.command else {
        init_logging(&log_path(data_dir.as_deref())?)?;
        return crate::engine::RunningHost::start(data_dir.as_deref(), cli.host_config())?.wait();
    };

    let request = match command {
        Command::Pair => Request::Pair,
        Command::Status => Request::Status,
        Command::Unpair { client } => Request::Unpair(client),
        Command::Clipboard { client, state } => Request::Clipboard {
            client,
            share: state.map(|state| state == "on"),
        },
        #[cfg(target_os = "macos")]
        Command::KeepDisplays { state } => Request::KeepDisplays(state.map(|state| state == "on")),
        #[cfg(target_os = "macos")]
        Command::MakeDisplay { mode, serial, name } => {
            let Err(error) = crate::mac::serve_made_display(mode, serial, &name);
            anyhow::bail!(error);
        }
        #[cfg(windows)]
        Command::Service(service_args) => {
            return service::run_service(
                service_args.command,
                data_dir,
                cli.port,
                cli.name,
                cli.bitrate_mbps,
            );
        }
        #[cfg(windows)]
        Command::EncodeTest(test) => return crate::win::encode_test(test),
    };
    #[cfg(windows)]
    let address = control::pipe_name_for_owner(cli.owner_sid.as_deref())?;
    #[cfg(target_os = "macos")]
    let address =
        crate::engine::control_socket_path(&crate::engine::host_data_dir(data_dir.as_deref())?);

    #[cfg(windows)]
    let status = matches!(request, Request::Status);
    let reply = match control::request(&address, request) {
        Ok(reply) => reply,
        #[cfg(windows)]
        Err(control::ControlError::NotRunning)
            if status
                && let Some(state) = crate::win::service::query_state()
                && state.is_active() =>
        {
            println!(
                "Service: {} ({}, waiting for an active desktop session)",
                crate::windows_service::SERVICE_NAME,
                state.label()
            );
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    match reply {
        Reply::Pairing {
            pin,
            valid_for_secs,
        } => {
            println!("Pairing PIN: {pin}");
            println!(
                "Enter it on the client within {} minutes.",
                valid_for_secs / 60
            );
        }
        Reply::Status(report) => {
            println!("Host: {} (port {})", report.host_name, report.port);
            #[cfg(windows)]
            if let Some(state) = crate::win::service::query_state()
                && state.is_active()
            {
                println!(
                    "Service: {} ({})",
                    crate::windows_service::SERVICE_NAME,
                    state.label()
                );
            }
            println!("Fingerprint: {}", report.fingerprint);
            match report.session {
                Some(client) => println!("Session: {client}"),
                None => println!("Session: none"),
            }
            println!(
                "Pairing: {}",
                if report.pairing_open {
                    "open"
                } else {
                    "closed"
                }
            );
            if report.paired.is_empty() {
                println!("Paired clients: none");
            }
            for client in report.paired {
                println!(
                    "Paired: {} ({}), clipboard {}",
                    client.name,
                    client.fingerprint.short(),
                    if client.share_clipboard {
                        "shared"
                    } else {
                        "not shared"
                    }
                );
            }
        }
        Reply::Unpaired(client) => {
            println!("Unpaired {} ({}).", client.name, client.fingerprint.short());
        }
        Reply::Clipboard(client) => {
            println!(
                "Sessions with {} {} the clipboard.",
                client.name,
                if client.share_clipboard {
                    "share"
                } else {
                    "do not share"
                }
            );
        }
        Reply::KeepDisplays(true) => println!(
            "Displays made for sessions stay when they end, until removed from the menu or the host quits."
        ),
        Reply::KeepDisplays(false) => println!("Displays made for sessions go when they end."),
        Reply::Error(message) => anyhow::bail!("the host refused the request: {message}"),
    }
    Ok(())
}

/// Logs to `path` and, when started from a terminal, there too.
#[cfg(any(target_os = "macos", windows))]
fn init_logging(path: &std::path::Path) -> anyhow::Result<()> {
    use std::fs::File;
    use std::io::IsTerminal;
    use std::sync::Mutex;

    use anyhow::Context;
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let file = File::options()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("cannot open the log {}", path.display()))?;
    let filter = std::env::var("RUST_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| s.parse::<Targets>().ok())
        .unwrap_or_else(|| Targets::new().with_default(LevelFilter::INFO));
    let to_file = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(Mutex::new(file));
    // Launched from Finder or in the background there is no terminal; from a shell, also log there.
    let to_terminal = std::io::stderr()
        .is_terminal()
        .then(|| tracing_subscriber::fmt::layer().with_writer(std::io::stderr));
    tracing_subscriber::registry()
        .with(filter)
        .with(to_file)
        .with(to_terminal)
        .try_init()
        .context("cannot initialize host logging")
}

/// Initializes file logging for the Session 0 Windows Service supervisor.
#[cfg(windows)]
pub(crate) fn init_service_logging(path: &std::path::Path) -> anyhow::Result<()> {
    init_logging(path)
}

#[cfg(any(target_os = "macos", windows))]
fn log_path(data_dir: Option<&std::path::Path>) -> anyhow::Result<PathBuf> {
    if data_dir.is_some() {
        return Ok(crate::engine::host_data_dir(data_dir)?.join("host.log"));
    }
    #[cfg(target_os = "macos")]
    {
        use anyhow::Context;

        let base = directories::BaseDirs::new().context("cannot find the home directory")?;
        Ok(base.home_dir().join("Library/Logs/deskstream/host.log"))
    }
    #[cfg(windows)]
    {
        let dirs = deskstream_net::store::app_dirs()?;
        Ok(dirs.data_local_dir().join("host").join("host.log"))
    }
}

#[cfg(windows)]
mod service {
    use std::path::PathBuf;

    use anyhow::{Context, anyhow};

    use super::ServiceCommand;
    use crate::control;
    use crate::control::pipe_policy::validate_sid;
    use crate::win::service::{self, InstallOutcome};
    use crate::windows_service::{SERVICE_NAME, ServiceConfig};

    fn resolve_service_data_root(data_dir_override: Option<PathBuf>) -> anyhow::Result<PathBuf> {
        match data_dir_override {
            Some(dir) => std::path::absolute(dir).context("could not resolve --data-dir"),
            None => Ok(deskstream_net::store::app_dirs()?.data_dir().to_owned()),
        }
    }

    pub fn run_service(
        command: ServiceCommand,
        data_dir_override: Option<PathBuf>,
        default_port: u16,
        default_name: Option<String>,
        default_bitrate_mbps: Option<u32>,
    ) -> anyhow::Result<()> {
        match command {
            ServiceCommand::Install {
                port,
                name,
                bitrate_mbps,
                owner_sid,
            } => {
                let exe = std::env::current_exe()
                    .context("could not locate the deskstream.exe executable")?;
                let data_root = resolve_service_data_root(data_dir_override)?;
                let host_dir = crate::engine::host_data_dir(Some(&data_root))?;
                // Create the host data folder as the installing user so it inherits their
                // per-user + SYSTEM ACLs and shares identity and pairings with the desktop app.
                std::fs::create_dir_all(&host_dir)
                    .with_context(|| format!("could not create {}", host_dir.display()))?;

                let owner_sid = match owner_sid {
                    Some(sid) => {
                        validate_sid(&sid).map_err(|reason| anyhow!(reason))?;
                        Some(sid)
                    }
                    None => Some(control::current_user_sid()?),
                };
                let config = ServiceConfig {
                    exe,
                    data_dir: data_root,
                    owner_sid,
                    port: port.unwrap_or(default_port),
                    name: name.or(default_name),
                    bitrate_mbps: bitrate_mbps.or(default_bitrate_mbps),
                };
                match service::install(&config)? {
                    InstallOutcome::Installed => {
                        println!("Installed Windows Service {SERVICE_NAME}.");
                        println!("Data directory: {}", host_dir.display());
                        println!("Port: {}", config.port);
                        println!(
                            "Start it now with `deskstream host service start` (it starts automatically at boot)."
                        );
                    }
                    InstallOutcome::Updated { running } => {
                        println!("Updated Windows Service {SERVICE_NAME}.");
                        println!("Data directory: {}", host_dir.display());
                        println!("Port: {}", config.port);
                        if running {
                            println!(
                                "The service is currently running; restart it (`deskstream host service stop` then `start`) to apply the updated configuration."
                            );
                        }
                    }
                }
                Ok(())
            }
            ServiceCommand::Uninstall => {
                if service::uninstall()? {
                    println!("Removed Windows Service {SERVICE_NAME}.");
                } else {
                    println!("Windows Service {SERVICE_NAME} is not installed.");
                }
                Ok(())
            }
            ServiceCommand::Start => {
                if service::start()? {
                    println!("Started Windows Service {SERVICE_NAME}.");
                } else {
                    println!("Windows Service {SERVICE_NAME} is already running.");
                }
                Ok(())
            }
            ServiceCommand::Stop => {
                if service::stop()? {
                    println!("Stopped Windows Service {SERVICE_NAME}.");
                } else {
                    println!("Windows Service {SERVICE_NAME} is already stopped.");
                }
                Ok(())
            }
            ServiceCommand::Restart { end_session } => {
                if !end_session && let Some(client) = service::session()? {
                    anyhow::bail!(
                        "Windows Service {SERVICE_NAME} has a session with {client}. End it first, or \
                         add --end-session"
                    );
                }
                service::stop()?;
                service::start()?;
                println!("Restarted Windows Service {SERVICE_NAME}.");
                Ok(())
            }
            ServiceCommand::Status => {
                let info = service::query_status()?;
                println!("Service: {SERVICE_NAME}");
                println!("State: {}", info.state.label());
                if let Some(pid) = info.pid {
                    println!("PID: {pid}");
                }
                if let Some(binary) = info.binary_path {
                    println!("Command: {binary}");
                }
                Ok(())
            }
            ServiceCommand::Run {
                port,
                name,
                bitrate_mbps,
                owner_sid,
            } => {
                let exe = std::env::current_exe()
                    .context("could not locate the deskstream.exe executable")?;
                let data_root = resolve_service_data_root(data_dir_override)?;
                if let Some(sid) = &owner_sid {
                    validate_sid(sid).map_err(|reason| anyhow!(reason))?;
                }
                let log_path = crate::engine::host_data_dir(Some(&data_root))?.join("service.log");
                let config = ServiceConfig {
                    exe,
                    data_dir: data_root,
                    owner_sid,
                    port: port.unwrap_or(default_port),
                    name: name.or(default_name),
                    bitrate_mbps: bitrate_mbps.or(default_bitrate_mbps),
                };
                service::run(config, log_path)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Debug, Parser)]
    struct TestHostCli {
        #[command(flatten)]
        host: Cli,
    }

    #[test]
    fn foreground_config_keeps_saved_display_policy_and_normalizes_names() {
        let mut config = TestHostCli::try_parse_from([
            "host",
            "--port",
            "9100",
            "--name",
            "  Studio  ",
            "--bitrate-mbps",
            "120",
        ])
        .unwrap()
        .host
        .host_config();
        assert_eq!(config.host_name(), "Studio");
        assert_eq!(config.port, 9100);
        assert_eq!(config.bitrate_mbps, Some(120));
        assert_eq!(config.keep_made_displays, None);
        assert_eq!(config.service_worker, None);

        config.name = Some("  \t ".into());
        assert_eq!(config.host_name(), crate::engine::default_host_name());
        config.name = None;
        assert_eq!(config.host_name(), crate::engine::default_host_name());
    }

    #[test]
    fn only_a_supervised_worker_has_a_stop_event_and_pipe_owner() {
        assert!(TestHostCli::try_parse_from(["host", "--service-worker"]).is_err());
        assert!(TestHostCli::try_parse_from(["host", "--stop-event", "event"]).is_err());
        let config = TestHostCli::try_parse_from([
            "host",
            "--service-worker",
            "--owner-sid",
            "S-1-5-21-42",
            "--stop-event",
            r"Global\DeskstreamStop",
        ])
        .unwrap()
        .host
        .host_config();
        let worker = config.service_worker.unwrap();
        assert_eq!(worker.owner_sid.as_deref(), Some("S-1-5-21-42"));
        assert_eq!(worker.stop_event, r"Global\DeskstreamStop");
    }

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
            (vec!["service", "restart"], |c| {
                matches!(c, ServiceCommand::Restart { end_session: false })
            }),
            (vec!["service", "restart", "--end-session"], |c| {
                matches!(c, ServiceCommand::Restart { end_session: true })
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
}
