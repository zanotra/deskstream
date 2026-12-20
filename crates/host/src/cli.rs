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
    #[cfg(windows)]
    #[arg(long, hide = true)]
    pub service_worker: bool,
    /// Internal: owning user SID for the control pipe when running as the Windows service worker.
    #[cfg(windows)]
    #[arg(long, hide = true, value_name = "SID")]
    pub owner_sid: Option<String>,
    /// Internal: global Win32 event name signaled by the Session 0 supervisor to stop this worker.
    #[cfg(windows)]
    #[arg(long, hide = true, value_name = "NAME")]
    pub stop_event: Option<String>,
}

impl Cli {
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
    EncodeTest {
        /// hevc-444-10, hevc-444, hevc or h264.
        format: deskstream_proto::control::VideoFormat,
        /// The stream, Annex B.
        out: PathBuf,
        /// The source pictures, raw RGBA one after another, for `deskstream decode-test --reference`.
        #[arg(long)]
        reference: Option<PathBuf>,
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 1080)]
        height: u32,
        #[arg(long, default_value_t = 60)]
        frames: u32,
        /// The test picture's size, as the display's would be, scaled to the stream's when it
        /// differs. Defaults to the stream's.
        #[arg(long, value_parser = parse_size)]
        source: Option<(u32, u32)>,
        #[arg(long, value_enum, default_value_t = crate::win::Pattern::Desktop)]
        pattern: crate::win::Pattern,
    },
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

    #[cfg(target_os = "macos")]
    if let Some(Command::MakeDisplay { mode, serial, name }) = &cli.command {
        let Err(error) = crate::mac::serve_made_display(*mode, *serial, name);
        anyhow::bail!(error);
    }

    #[cfg(windows)]
    if let Some(Command::Service(service_args)) = cli.command {
        return host::run_service(
            service_args.command,
            data_dir,
            cli.port,
            cli.name,
            cli.bitrate_mbps,
        );
    }

    #[cfg(windows)]
    let paths = host::paths(data_dir.as_deref(), cli.owner_sid.as_deref())?;
    #[cfg(target_os = "macos")]
    let paths = host::paths(data_dir.as_deref())?;

    let reply = match cli.command {
        None => {
            #[cfg(windows)]
            {
                return host::run(
                    &paths,
                    cli.port,
                    cli.name,
                    cli.bitrate_mbps,
                    cli.service_worker,
                    cli.owner_sid.as_deref(),
                    cli.stop_event,
                );
            }
            #[cfg(target_os = "macos")]
            {
                return host::run(&paths, cli.port, cli.name, cli.bitrate_mbps);
            }
        }
        Some(Command::Pair) => control::request(&paths.control, Request::Pair)?,
        Some(Command::Status) => match control::request(&paths.control, Request::Status) {
            Ok(reply) => reply,
            #[cfg(windows)]
            Err(control::ControlError::NotRunning) => {
                if let Some(state) = crate::win::service::query_state()
                    && state.is_active()
                {
                    println!(
                        "Service: {} ({}, waiting for an active desktop session)",
                        crate::windows_service::SERVICE_NAME,
                        state.label()
                    );
                    return Ok(());
                }
                return Err(control::ControlError::NotRunning.into());
            }
            Err(error) => return Err(error.into()),
        },
        Some(Command::Unpair { client }) => {
            control::request(&paths.control, Request::Unpair(client))?
        }
        #[cfg(target_os = "macos")]
        Some(Command::MakeDisplay { .. }) => unreachable!("handled before the paths"),
        #[cfg(target_os = "macos")]
        Some(Command::KeepDisplays { state }) => {
            let keep = state.map(|state| state == "on");
            control::request(&paths.control, Request::KeepDisplays(keep))?
        }
        #[cfg(windows)]
        Some(Command::Service(_)) => unreachable!("handled before the paths"),
        #[cfg(windows)]
        Some(Command::EncodeTest {
            format,
            out,
            reference,
            width,
            height,
            frames,
            source,
            pattern,
        }) => {
            return crate::win::encode_test(
                format,
                pattern,
                source.unwrap_or((width, height)),
                (width, height),
                frames,
                &out,
                reference.as_deref(),
            );
        }
        Some(Command::Clipboard { client, state }) => {
            let share = state.map(|state| state == "on");
            control::request(&paths.control, Request::Clipboard { client, share })?
        }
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
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, Layer};

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let file = File::options()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("cannot open the log {}", path.display()))?;
    let filter = || EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let to_file = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .with_filter(filter());
    // Launched from Finder or in the background there is no terminal; from a shell, also log there.
    let to_terminal = std::io::stderr().is_terminal().then(|| {
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_filter(filter())
    });
    let _ = tracing_subscriber::registry()
        .with(to_file)
        .with(to_terminal)
        .try_init();
    Ok(())
}

/// Initializes file logging for the Session 0 Windows Service supervisor.
#[cfg(windows)]
pub(crate) fn init_service_logging(path: &std::path::Path) -> anyhow::Result<()> {
    init_logging(path)
}

/// Where the host keeps its shared device identity and pairings, takes control requests and logs.
#[cfg(any(target_os = "macos", windows))]
struct Paths {
    identity: PathBuf,
    data: PathBuf,
    control: crate::control::Address,
    log: PathBuf,
}

/// Starts the host named `name`: its control channel answering and its QUIC endpoint bound.
/// Returns the runtime both run on, the host handle, the QUIC endpoint (for clean shutdown), and
/// the future that serves clients until the endpoint closes.
#[cfg(any(target_os = "macos", windows))]
#[allow(clippy::too_many_arguments)]
fn start(
    paths: &Paths,
    port: u16,
    name: String,
    os: deskstream_proto::control::Os,
    machine: Option<deskstream_proto::control::Machine>,
    platform: std::sync::Arc<dyn deskstream_net::host::HostPlatform>,
    keep_made: Option<std::sync::Arc<dyn crate::control::KeepMadeDisplays>>,
    #[cfg(windows)] allowed_user_sid: Option<&str>,
) -> anyhow::Result<(
    tokio::runtime::Runtime,
    deskstream_net::host::Host,
    quinn::Endpoint,
    impl std::future::Future<Output = ()> + Send + 'static,
)> {
    use std::net::{Ipv6Addr, SocketAddr};

    use anyhow::Context;
    use deskstream_net::host::Host;
    use deskstream_net::identity::Identity;
    use deskstream_net::store::PairedClients;
    use deskstream_net::transport;
    use tracing::info;

    use crate::control::{self, HostInfo};

    let identity = Identity::load_or_create(&paths.identity)?;
    let clients = PairedClients::load(paths.data.join(deskstream_net::store::PAIRED_CLIENTS_FILE))?;
    let runtime = crate::engine::build_runtime()?;
    let host = Host::new(
        name.clone(),
        os,
        machine,
        clients,
        platform,
        runtime.handle().clone(),
    );
    let info = HostInfo {
        host_name: name.clone(),
        fingerprint: identity.fingerprint().to_string(),
        port,
        keep_made,
    };
    let (listener, endpoint) = {
        let _runtime = runtime.enter();
        // The control channel first: a second copy of the host stops here with a clear message.
        #[cfg(windows)]
        let listener = control::bind_for_user(&paths.control, allowed_user_sid)?;
        #[cfg(not(windows))]
        let listener = control::bind(&paths.control)?;
        let listen = SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port);
        let endpoint = transport::host_endpoint(&identity, listen)
            .with_context(|| format!("cannot listen on UDP port {port}"))?;
        (listener, endpoint)
    };
    runtime.spawn(control::serve(listener, host.clone(), info));
    info!(%name, port, fingerprint = %identity.fingerprint().short(), "host listening");
    let serving = host.clone();
    let serve_endpoint = endpoint.clone();
    Ok((runtime, host, endpoint, async move {
        serving.serve(serve_endpoint).await
    }))
}

#[cfg(target_os = "macos")]
mod host {
    use std::path::Path;
    use std::sync::Arc;

    use anyhow::Context;
    use deskstream_proto::control::Os;
    use objc2::MainThreadMarker;

    use super::{Paths, init_logging, start};
    use crate::mac::{self, MacPlatform, permissions};

    pub fn paths(data_dir_override: Option<&Path>) -> anyhow::Result<Paths> {
        let identity = deskstream_net::store::identity_dir(data_dir_override)?;
        let data = crate::engine::host_data_dir(data_dir_override)?;
        let log = if data_dir_override.is_some() {
            data.join("host.log")
        } else {
            let base = directories::BaseDirs::new().context("cannot find the home directory")?;
            base.home_dir().join("Library/Logs/deskstream/host.log")
        };
        Ok(Paths {
            identity,
            control: data.join("control.sock"),
            log,
            data,
        })
    }

    pub fn run(
        paths: &Paths,
        port: u16,
        name: Option<String>,
        bitrate_mbps: Option<u32>,
    ) -> anyhow::Result<()> {
        let mtm = MainThreadMarker::new().context("the host must start on the main thread")?;
        init_logging(&paths.log)?;
        let name = name.unwrap_or_else(mac::computer_name);
        let platform = Arc::new(MacPlatform::new(
            bitrate_mbps.map(|mbps| mbps * 1_000_000),
            &paths.data,
        ));
        let made = platform.made_displays();
        let keep_made = made.available().then(|| Arc::new(made.clone()) as _);
        let (runtime, host, _endpoint, serve) = start(
            paths,
            port,
            name,
            Os::MacOs,
            mac::machine(),
            platform,
            keep_made,
        )?;
        // Only once this copy is the host, as another stops at the control channel, and before
        // serving, so a session that starts at once finds the kept displays.
        made.restore();
        runtime.spawn(serve);

        // Ask once at launch so the system prompts appear while someone is at the Mac.
        if !permissions::screen_recording_allowed() {
            permissions::request_screen_recording();
        }
        permissions::accessibility_allowed(true);

        mac::app::run(mtm, host, made);
        Ok(())
    }
}

#[cfg(windows)]
mod host {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use anyhow::{Context, anyhow, bail};
    use deskstream_proto::CloseCode;
    use deskstream_proto::control::Os;

    use super::{Paths, ServiceCommand, init_logging, start};
    use crate::control;
    use crate::control::pipe_policy::validate_sid;
    use crate::win::service::{self, InstallOutcome};
    use crate::win::{self, WinPlatform};
    use crate::windows_service::{SERVICE_NAME, ServiceConfig};

    pub fn paths(
        data_dir_override: Option<&Path>,
        owner_sid: Option<&str>,
    ) -> anyhow::Result<Paths> {
        let identity = deskstream_net::store::identity_dir(data_dir_override)?;
        let data = crate::engine::host_data_dir(data_dir_override)?;
        let log = if data_dir_override.is_some() {
            data.join("host.log")
        } else {
            let dirs = deskstream_net::store::app_dirs()?;
            dirs.data_local_dir().join("host").join("host.log")
        };
        Ok(Paths {
            identity,
            control: control::pipe_name_for_owner(owner_sid)?,
            log,
            data,
        })
    }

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

    pub fn run(
        paths: &Paths,
        port: u16,
        name: Option<String>,
        bitrate_mbps: Option<u32>,
        service_worker: bool,
        owner_sid: Option<&str>,
        stop_event: Option<String>,
    ) -> anyhow::Result<()> {
        if !service_worker && let Some(conflict) = crate::engine::service_conflict_message() {
            bail!("{conflict}");
        }
        win::enable_dpi_awareness();
        init_logging(&paths.log)?;
        let name = name.unwrap_or_else(win::computer_name);
        let platform = Arc::new(WinPlatform::new(bitrate_mbps.map(|mbps| mbps * 1_000_000)));
        let (runtime, host, endpoint, serve) = start(
            paths,
            port,
            name,
            Os::Windows,
            win::machine(),
            platform,
            None,
            owner_sid,
        )?;
        let _displays = win::publish_displays(host.clone());
        if let Some(event_name) = stop_event {
            let stop_host = host.clone();
            let stop_endpoint = endpoint.clone();
            service::watch_stop_event(event_name, move || {
                stop_host.close_pairing();
                stop_host.disconnect();
                stop_endpoint.close((CloseCode::Normal as u32).into(), b"service stopping");
            })?;
        }
        runtime.block_on(serve);
        Ok(())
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
}
