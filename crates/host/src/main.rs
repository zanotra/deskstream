use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// The macstream host: shares this Mac's screen with a paired PC and takes its keyboard and mouse.
#[derive(Parser)]
#[command(name = "macstream-host", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// UDP port to listen on.
    #[arg(long, default_value_t = macstream_proto::DEFAULT_PORT)]
    port: u16,
    /// Name shown to clients. Defaults to the Mac's computer name.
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
    /// Forget a paired PC and end its session. Name it, or give the start of its fingerprint.
    Unpair { client: String },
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

#[cfg(not(target_os = "macos"))]
fn run(_cli: Cli) -> anyhow::Result<()> {
    anyhow::bail!("macstream-host runs on macOS only")
}

#[cfg(target_os = "macos")]
fn run(cli: Cli) -> anyhow::Result<()> {
    use macstream_host::control::{self, Reply, Request};

    let paths = host::Paths::new()?;
    let reply = match cli.command {
        None => return host::run(&paths, cli.port, cli.name, cli.bitrate_mbps),
        Some(Command::Pair) => control::request(&paths.socket, Request::Pair)?,
        Some(Command::Status) => control::request(&paths.socket, Request::Status)?,
        Some(Command::Unpair { client }) => {
            control::request(&paths.socket, Request::Unpair(client))?
        }
    };
    match reply {
        Reply::Pairing {
            pin,
            valid_for_secs,
        } => {
            println!("Pairing PIN: {pin}");
            println!("Enter it on the PC within {} minutes.", valid_for_secs / 60);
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
                println!("Paired: {} ({})", client.name, client.fingerprint.short());
            }
        }
        Reply::Unpaired(client) => {
            println!("Unpaired {} ({}).", client.name, client.fingerprint.short());
        }
        Reply::Error(message) => anyhow::bail!("the host refused the request: {message}"),
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod host {
    use std::fs::File;
    use std::io::IsTerminal;
    use std::net::{Ipv6Addr, SocketAddr};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use anyhow::Context;
    use macstream_host::control::{self, HostInfo};
    use macstream_host::mac::{self, MacPlatform, permissions};
    use macstream_net::host::Host;
    use macstream_net::identity::Identity;
    use macstream_net::store::PairedClients;
    use macstream_net::transport;
    use objc2::MainThreadMarker;
    use tracing::info;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, Layer};

    pub struct Paths {
        pub data: PathBuf,
        pub socket: PathBuf,
        pub log: PathBuf,
    }

    impl Paths {
        pub fn new() -> anyhow::Result<Self> {
            let dirs = directories::ProjectDirs::from("com", "zanotra", "macstream")
                .context("cannot find the home directory")?;
            let base = directories::BaseDirs::new().context("cannot find the home directory")?;
            let data = dirs.data_dir().to_owned();
            Ok(Self {
                socket: data.join("control.sock"),
                log: base.home_dir().join("Library/Logs/macstream/host.log"),
                data,
            })
        }
    }

    fn init_logging(path: &std::path::Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let file = File::options()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("cannot open the log {}", path.display()))?;
        let filter =
            || EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        let to_file = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(Mutex::new(file))
            .with_filter(filter());
        // Launched from Finder there is no terminal; from a shell, also log there.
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

    pub fn run(
        paths: &Paths,
        port: u16,
        name: Option<String>,
        bitrate_mbps: Option<u32>,
    ) -> anyhow::Result<()> {
        let mtm = MainThreadMarker::new().context("the host must start on the main thread")?;
        init_logging(&paths.log)?;
        let identity = Identity::load_or_create(&paths.data)?;
        let clients = PairedClients::load(paths.data.join("paired-clients.json"))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("macstream-net")
            .build()
            .context("cannot start the network runtime")?;

        let name = name.unwrap_or_else(mac::computer_name);
        let platform = Arc::new(MacPlatform::new(bitrate_mbps.map(|mbps| mbps * 1_000_000)));
        let host = Host::new(
            name.clone(),
            mac::machine(),
            clients,
            platform,
            runtime.handle().clone(),
        );
        let info = HostInfo {
            host_name: name.clone(),
            fingerprint: identity.fingerprint().to_string(),
            port,
        };

        let (listener, endpoint) = {
            let _runtime = runtime.enter();
            // The socket first: a second copy of the host stops here with a clear message.
            let listener = control::bind(&paths.socket)?;
            let listen = SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port);
            let endpoint = transport::host_endpoint(&identity, listen)
                .with_context(|| format!("cannot listen on UDP port {port}"))?;
            (listener, endpoint)
        };
        runtime.spawn(control::serve(listener, host.clone(), info));
        let serving = host.clone();
        runtime.spawn(async move { serving.serve(endpoint).await });
        info!(%name, port, fingerprint = %identity.fingerprint().short(), "host listening");

        // Ask once at launch so the system prompts appear while someone is at the Mac.
        if !permissions::screen_recording_allowed() {
            permissions::request_screen_recording();
        }
        permissions::accessibility_allowed(true);

        mac::app::run(mtm, host);
        Ok(())
    }
}
