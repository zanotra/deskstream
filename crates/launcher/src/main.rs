// The desktop app is a windowed app on Windows: without this, starting it from the tray or Start
// opens a console beside it. CLI subcommands re-attach to the parent console when started from a
// terminal.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(any(windows, target_os = "macos"))]
mod app;
#[cfg(any(windows, target_os = "macos"))]
mod host_control;
#[cfg(any(windows, target_os = "macos"))]
mod network;
#[cfg(any(windows, target_os = "macos"))]
mod platform;
#[cfg(any(windows, target_os = "macos"))]
mod session;
mod system;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Remote desktop for your Macs and Windows PCs.
#[derive(Debug, Parser)]
#[command(name = "deskstream", version)]
struct Cli {
    /// Start as at sign-in: wait in the tray or menu bar unless Settings shows the window then.
    #[arg(long)]
    background: bool,
    /// Where to keep this computer's client identity, paired devices and settings, instead of
    /// the per-user default.
    #[arg(long, global = true, value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// The process of the copy an update replaced, for this one to wait for.
    #[arg(long, hide = true, value_name = "PID")]
    updated_from: Option<u32>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(flatten)]
    Client(deskstream_client::cli::Command),
    /// Share this computer's screen with paired clients, or control the running host.
    Host(deskstream_host::cli::Cli),
    /// Put a downloaded update in this copy's place as an administrator. The launcher runs this
    /// itself where its account may not.
    #[cfg(windows)]
    #[command(hide = true)]
    InstallUpdate {
        dir: PathBuf,
        /// End a session the Windows service hosts.
        #[arg(long)]
        end_session: bool,
    },
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return handle_parse_error(error),
    };
    match cli.command {
        Some(Command::Client(command)) => {
            #[cfg(windows)]
            let _ = system::attach_parent_console();
            init_client_logging();
            let client_cli = deskstream_client::cli::Cli {
                data_dir: cli.data_dir,
                command,
            };
            match deskstream_client::run(client_cli) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("deskstream: {error:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(Command::Host(host_cli)) => {
            #[cfg(windows)]
            if !host_cli.is_background_service_process() {
                let _ = system::attach_parent_console();
            }
            match deskstream_host::cli::run(host_cli, cli.data_dir) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("deskstream: {error:#}");
                    ExitCode::FAILURE
                }
            }
        }
        #[cfg(windows)]
        Some(Command::InstallUpdate { dir, end_session }) => {
            let _ = system::attach_parent_console();
            init_client_logging();
            app::updater::win::install_as_administrator(&dir, end_session).unwrap_or_else(|error| {
                eprintln!("deskstream: {error:#}");
                ExitCode::FAILURE
            })
        }
        None => run_app(cli.background, cli.data_dir, cli.updated_from),
    }
}

fn handle_parse_error(error: clap::Error) -> ExitCode {
    let failed = error.use_stderr();
    #[cfg(windows)]
    {
        if system::attach_parent_console() {
            let _ = error.print();
        } else {
            system::tell(&error.to_string(), failed);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = error.print();
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn log_filter(value: Option<&str>) -> tracing_subscriber::filter::Targets {
    use tracing_subscriber::filter::{LevelFilter, Targets};
    value
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| s.parse::<Targets>().ok())
        .unwrap_or_else(|| Targets::new().with_default(LevelFilter::INFO))
}

fn log_subscriber<W>(
    filter: tracing_subscriber::filter::Targets,
    writer: W,
    ansi: bool,
) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    use tracing_subscriber::prelude::*;

    // At this level quinn prints every frame it receives, a host's address token among them. A
    // filter of its own, because no `RUST_LOG` may ask for that.
    let no_tokens = tracing_subscriber::filter::filter_fn(|event| {
        event.target() != "quinn_proto::connection" || *event.level() != tracing::Level::TRACE
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(no_tokens)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_ansi(ansi),
        )
}

fn init_client_logging() {
    use tracing_subscriber::util::SubscriberInitExt;

    let filter = log_filter(std::env::var("RUST_LOG").ok().as_deref());
    // Colour codes would litter a log or report redirected to a file.
    let ansi = std::io::stderr().is_terminal();
    log_subscriber(filter, std::io::stderr, ansi).init();
}

#[cfg(any(windows, target_os = "macos"))]
fn run_app(background: bool, data_dir: Option<PathBuf>, updated_from: Option<u32>) -> ExitCode {
    match app::run(app::Options {
        background,
        data_dir,
        updated_from,
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error:#}");
            system::tell(&format!("DeskStream could not start.\n\n{error:#}"), true);
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn run_app(_background: bool, _data_dir: Option<PathBuf>, _updated_from: Option<u32>) -> ExitCode {
    eprintln!(
        "deskstream: the desktop app runs on Windows and macOS; pass a subcommand such as `pair` or `hosts`"
    );
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;

    use super::*;

    #[test]
    fn log_levels_and_target_overrides() {
        use tracing_subscriber::filter::LevelFilter;
        for value in [None, Some(""), Some("net=invalid")] {
            assert_eq!(log_filter(value).default_level(), Some(LevelFilter::INFO));
        }
        let filter = log_filter(Some("warn,net=debug"));
        assert_eq!(filter.default_level(), Some(LevelFilter::WARN));
        assert_eq!(filter.iter().next(), Some(("net", LevelFilter::DEBUG)));
    }

    #[test]
    fn no_log_filter_prints_address_tokens() {
        for value in [
            "trace",
            "quinn_proto::connection=trace",
            "quinn_proto::connection[{message}]=trace",
        ] {
            let log = tempfile::NamedTempFile::new().unwrap();
            let writer = std::sync::Mutex::new(log.reopen().unwrap());
            let subscriber = log_subscriber(log_filter(Some(value)), writer, false);
            tracing::subscriber::with_default(subscriber, || {
                tracing::trace!(target: "quinn_proto::connection", "got frame NewToken");
                tracing::debug!(target: "quinn_proto::connection", "kept");
            });
            let log = std::fs::read_to_string(log.path()).unwrap();
            assert!(log.contains("kept") && !log.contains("NewToken"), "{log}");
        }
    }

    #[test]
    fn desktop_app_flags_parse() {
        let cli = Cli::try_parse_from(["deskstream"]).unwrap();
        assert!(!cli.background);
        assert_eq!(cli.data_dir, None);
        assert!(cli.command.is_none());

        let cli =
            Cli::try_parse_from(["deskstream", "--background", "--data-dir", "/tmp/ds"]).unwrap();
        assert!(cli.background);
        assert_eq!(cli.data_dir, Some(PathBuf::from("/tmp/ds")));
        assert!(cli.command.is_none());
    }

    #[test]
    fn launcher_session_args_parse_through_unified_cli() {
        let program = std::iter::once(OsString::from("deskstream"));
        let args =
            deskstream_client::cli::launcher_session(Some(Path::new("/tmp/data")), "10.0.0.5");
        let cli = Cli::try_parse_from(program.chain(args)).unwrap();
        assert_eq!(cli.data_dir, Some(PathBuf::from("/tmp/data")));
        assert!(matches!(
            cli.command,
            Some(Command::Client(deskstream_client::cli::Command::Connect {
                host,
                report: true,
                end_with_stdin: true,
                ..
            })) if host == "10.0.0.5"
        ));

        let program = std::iter::once(OsString::from("deskstream"));
        let args = deskstream_client::cli::launcher_session(None, "10.0.0.5");
        let cli = Cli::try_parse_from(program.chain(args)).unwrap();
        assert_eq!(cli.data_dir, None);
    }

    #[test]
    fn client_and_host_subcommands_parse() {
        let cli = Cli::try_parse_from(["deskstream", "pair", "10.0.0.5", "123", "456"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Client(deskstream_client::cli::Command::Pair { address, pin }))
                if address == "10.0.0.5" && pin == ["123", "456"]
        ));

        let cli = Cli::try_parse_from([
            "deskstream",
            "--data-dir",
            "/tmp/ds",
            "host",
            "--port",
            "9000",
            "--name",
            "Studio",
        ])
        .unwrap();
        assert_eq!(cli.data_dir, Some(PathBuf::from("/tmp/ds")));
        assert!(matches!(
            cli.command,
            Some(Command::Host(deskstream_host::cli::Cli {
                command: None,
                port: 9000,
                name: Some(name),
                bitrate_mbps: None,
                ..
            })) if name == "Studio"
        ));

        let cli = Cli::try_parse_from(["deskstream", "host", "pair"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Host(deskstream_host::cli::Cli {
                command: Some(deskstream_host::cli::Command::Pair),
                ..
            }))
        ));

        let cli = Cli::try_parse_from(["deskstream", "host", "status"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Host(deskstream_host::cli::Cli {
                command: Some(deskstream_host::cli::Command::Status),
                ..
            }))
        ));

        let cli = Cli::try_parse_from(["deskstream", "host", "clipboard", "PC", "off"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Host(deskstream_host::cli::Cli {
                command: Some(deskstream_host::cli::Command::Clipboard {
                    client,
                    state: Some(state),
                }),
                ..
            })) if client == "PC" && state == "off"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_service_subcommands_and_worker_flags_parse() {
        let cli = Cli::try_parse_from([
            "deskstream",
            "--data-dir",
            r"C:\Users\Alice\AppData\Roaming\zanotra\deskstream\data",
            "host",
            "service",
            "run",
            "--port",
            "7420",
            "--owner-sid",
            "S-1-5-21-1-2-3-1001",
            "--name",
            "Studio PC",
            "--bitrate-mbps",
            "150",
        ])
        .unwrap();
        let Some(Command::Host(host_cli)) = &cli.command else {
            panic!("expected host command");
        };
        assert!(host_cli.is_background_service_process());
        assert!(matches!(
            host_cli.command,
            Some(deskstream_host::cli::Command::Service(
                deskstream_host::cli::ServiceArgs {
                    command: deskstream_host::cli::ServiceCommand::Run {
                        port: Some(7420),
                        name: Some(ref name),
                        bitrate_mbps: Some(150),
                        owner_sid: Some(ref sid),
                    }
                }
            )) if name == "Studio PC" && sid == "S-1-5-21-1-2-3-1001"
        ));

        let cli = Cli::try_parse_from([
            "deskstream",
            "--data-dir",
            r"C:\data",
            "host",
            "--service-worker",
            "--stop-event",
            r"Global\deskstream-worker-stop-1-1",
            "--owner-sid",
            "S-1-5-21-1-2-3-1001",
            "--port",
            "9000",
        ])
        .unwrap();
        let Some(Command::Host(host_cli)) = &cli.command else {
            panic!("expected host command");
        };
        assert!(host_cli.is_background_service_process());
        assert!(host_cli.service_worker);
        assert_eq!(host_cli.port, 9000);
        assert_eq!(host_cli.owner_sid.as_deref(), Some("S-1-5-21-1-2-3-1001"));
        assert_eq!(
            host_cli.stop_event.as_deref(),
            Some(r"Global\deskstream-worker-stop-1-1")
        );
    }
}
