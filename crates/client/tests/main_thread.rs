//! A Mac's main thread waiting for a thread that drops a `MainThreadBound`, as the session window
//! waits for its render thread.

#[cfg(target_os = "macos")]
fn main() {
    use std::time::Duration;

    use dispatch2::MainThreadBound;
    use objc2::MainThreadMarker;
    use objc2_foundation::NSObject;

    let mtm = MainThreadMarker::new().expect("a test without the harness runs on the main thread");
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(10));
        eprintln!("joining a thread that drops a MainThreadBound deadlocked");
        std::process::exit(1);
    });
    let bound = MainThreadBound::new(NSObject::new(), mtm);
    let thread = std::thread::spawn(move || drop(bound));
    deskstream_client::main_thread::join(mtm, thread).expect("the thread panicked");
    println!("joining a thread that drops a MainThreadBound: ok");
}

#[cfg(not(target_os = "macos"))]
fn main() {}
