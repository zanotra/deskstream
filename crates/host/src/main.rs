use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// The macstream host: shares this computer's screen with a paired client and takes its keyboard
/// and mouse.
#[derive(Parser)]
#[command(name = "macstream-host", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// UDP port to listen on.
    #[arg(long, default_value_t = macstream_proto::DEFAULT_PORT)]
    port: u16,
    /// Name shown to clients. Defaults to the computer's name.
    #[arg(long)]
    name: Option<String>,
    /// Video bitrate in megabits per second. Defaults to one chosen from size and frame rate.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
    bitrate_mbps: Option<u32>,
}

#[derive(Subcommand)]
enum Command {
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
        mode: macstream_proto::control::VirtualMode,
        #[arg(long)]
        serial: u32,
        #[arg(long)]
        name: String,
    },
    /// Encode a moving test picture without a display or a client, and write the stream and the
    /// pictures it was made from, to check the encoder.
    #[cfg(windows)]
    #[command(hide = true)]
    EncodeTest {
        /// hevc-444-10, hevc-444, hevc or h264.
        format: macstream_proto::control::VideoFormat,
        /// The stream, Annex B.
        out: std::path::PathBuf,
        /// The source pictures, raw RGBA one after another, for `macstream decode-test --reference`.
        #[arg(long)]
        reference: Option<std::path::PathBuf>,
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
        #[arg(long, value_enum, default_value_t = macstream_host::win::Pattern::Desktop)]
        pattern: macstream_host::win::Pattern,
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

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("macstream-host: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn run(_cli: Cli) -> anyhow::Result<()> {
    anyhow::bail!("macstream-host runs on macOS and Windows only")
}

#[cfg(any(target_os = "macos", windows))]
fn run(cli: Cli) -> anyhow::Result<()> {
    use macstream_host::control::{self, Reply, Request};

    #[cfg(target_os = "macos")]
    if let Some(Command::MakeDisplay { mode, serial, name }) = &cli.command {
        let Err(error) = macstream_host::mac::serve_made_display(*mode, *serial, name);
        anyhow::bail!(error);
    }
    let paths = host::paths()?;
    let reply = match cli.command {
        None => return host::run(&paths, cli.port, cli.name, cli.bitrate_mbps),
        Some(Command::Pair) => control::request(&paths.control, Request::Pair)?,
        Some(Command::Status) => control::request(&paths.control, Request::Status)?,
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
            return macstream_host::win::encode_test(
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
    tracing_subscriber::registry()
        .with(to_file)
        .with(to_terminal)
        .init();
    Ok(())
}

/// Where the host keeps its identity and pairings, takes control requests and logs.
#[cfg(any(target_os = "macos", windows))]
struct Paths {
    data: std::path::PathBuf,
    control: macstream_host::control::Address,
    log: std::path::PathBuf,
}

/// Starts the host named `name`: its control channel answering and its QUIC endpoint bound.
/// Returns the runtime both run on, and the future that serves clients until the endpoint
/// closes, for the caller to run beside whatever else it does.
#[cfg(any(target_os = "macos", windows))]
fn start(
    paths: &Paths,
    port: u16,
    name: String,
    os: macstream_proto::control::Os,
    machine: Option<macstream_proto::control::Machine>,
    platform: std::sync::Arc<dyn macstream_net::host::HostPlatform>,
    keep_made: Option<std::sync::Arc<dyn macstream_host::control::KeepMadeDisplays>>,
) -> anyhow::Result<(
    tokio::runtime::Runtime,
    macstream_net::host::Host,
    impl std::future::Future<Output = ()> + Send + 'static,
)> {
    use std::net::{Ipv6Addr, SocketAddr};

    use anyhow::Context;
    use macstream_host::control::{self, HostInfo};
    use macstream_net::host::Host;
    use macstream_net::identity::Identity;
    use macstream_net::store::PairedClients;
    use macstream_net::transport;
    use tracing::info;

    let identity = Identity::load_or_create(&paths.data)?;
    let clients = PairedClients::load(paths.data.join("paired-clients.json"))?;
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all().thread_name("macstream-net");
    #[cfg(target_os = "macos")]
    builder.on_thread_start(macstream_host::mac::raise_thread_qos);
    let runtime = builder
        .build()
        .context("cannot start the network runtime")?;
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
        let listener = control::bind(&paths.control)?;
        let listen = SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port);
        let endpoint = transport::host_endpoint(&identity, listen)
            .with_context(|| format!("cannot listen on UDP port {port}"))?;
        (listener, endpoint)
    };
    runtime.spawn(control::serve(listener, host.clone(), info));
    info!(%name, port, fingerprint = %identity.fingerprint().short(), "host listening");
    let serving = host.clone();
    Ok((runtime, host, async move { serving.serve(endpoint).await }))
}

#[cfg(target_os = "macos")]
mod host {
    use std::sync::Arc;

    use anyhow::Context;
    use macstream_host::mac::{self, MacPlatform, permissions};
    use macstream_proto::control::Os;
    use objc2::MainThreadMarker;

    use super::{Paths, init_logging, start};

    pub fn paths() -> anyhow::Result<Paths> {
        let dirs = directories::ProjectDirs::from("com", "zanotra", "macstream")
            .context("cannot find the home directory")?;
        let base = directories::BaseDirs::new().context("cannot find the home directory")?;
        let data = dirs.data_dir().to_owned();
        Ok(Paths {
            control: data.join("control.sock"),
            log: base.home_dir().join("Library/Logs/macstream/host.log"),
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
        let (runtime, host, serve) = start(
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
    use std::sync::Arc;

    use anyhow::Context;
    use macstream_host::control;
    use macstream_host::win::{self, WinPlatform};
    use macstream_proto::control::Os;

    use super::{Paths, init_logging, start};

    pub fn paths() -> anyhow::Result<Paths> {
        let dirs = directories::ProjectDirs::from("com", "zanotra", "macstream")
            .context("cannot find the per-user app data directory")?;
        Ok(Paths {
            // Apart from the client's data on the same PC, so each role has an identity of its
            // own.
            data: dirs.data_dir().join("host"),
            control: control::pipe_name()?,
            log: dirs.data_local_dir().join("host").join("host.log"),
        })
    }

    pub fn run(
        paths: &Paths,
        port: u16,
        name: Option<String>,
        bitrate_mbps: Option<u32>,
    ) -> anyhow::Result<()> {
        win::enable_dpi_awareness();
        init_logging(&paths.log)?;
        let name = name.unwrap_or_else(win::computer_name);
        let platform = Arc::new(WinPlatform::new(bitrate_mbps.map(|mbps| mbps * 1_000_000)));
        let (runtime, host, serve) = start(
            paths,
            port,
            name,
            Os::Windows,
            win::machine(),
            platform,
            None,
        )?;
        win::publish_displays(host);
        runtime.block_on(serve);
        Ok(())
    }
}
