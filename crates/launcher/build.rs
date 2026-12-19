fn main() {
    // The tray only exists on Windows; elsewhere the window alone builds, for tests and snapshots.
    let root = if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        deskstream_app_icon::windows("deskstream-launcher", "deskstream launcher")
            .expect("could not embed the launcher icon");
        "ui/windows.slint"
    } else {
        "ui/launcher.slint"
    };
    if let Err(error) = slint_build::compile(root) {
        panic!("could not compile {root}: {error}");
    }
}
