// The launcher is a windowed app: without this, starting it from the tray or Start opens a
// console beside it.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod frame;
#[cfg(windows)]
mod session;
#[cfg(windows)]
mod system;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use clap::Parser;

    let options = match app::Options::try_parse() {
        Ok(options) => options,
        // Help, the version and mistakes alike, since there is no console to print them on.
        Err(error) => {
            let failed = error.use_stderr();
            system::tell(&error.to_string(), failed);
            return if failed {
                std::process::ExitCode::FAILURE
            } else {
                std::process::ExitCode::SUCCESS
            };
        }
    };
    match app::run(options) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error:#}");
            system::tell(&format!("deskstream could not start.\n\n{error:#}"), true);
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("deskstream-launcher: the launcher runs on Windows");
    std::process::ExitCode::FAILURE
}
