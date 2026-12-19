fn main() {
    // The tray builds on Windows and macOS; elsewhere the window alone builds, for tests and
    // snapshots.
    let target = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let root = match target.as_str() {
        "windows" => {
            deskstream_app_icon::windows("deskstream", "deskstream")
                .expect("could not embed the app icon");
            "ui/app.slint"
        }
        "macos" => "ui/app.slint",
        _ => "ui/launcher.slint",
    };
    if let Err(error) = slint_build::compile(root) {
        panic!("could not compile {root}: {error}");
    }
}
