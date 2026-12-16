//! Ending a session the ordinary way when the process is asked to stop, so it still reports.

use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tracing::warn;

/// Calls `end` with the reason when this process is asked to stop: Ctrl+C, SIGTERM or SIGHUP, or
/// on Windows its console closing. Watches from before it returns. From then on, for as long as
/// the process runs, those requests no longer end it by themselves.
pub fn on_request(runtime: &Handle, end: impl FnOnce(String) + Send + 'static) -> JoinHandle<()> {
    let _context = runtime.enter();
    let requested = requests();
    runtime.spawn(async move {
        match requested {
            Ok(requested) => end(format!("macstream was asked to stop ({})", requested.await)),
            Err(error) => {
                warn!("stopping macstream would lose the session's report: {error}");
            }
        }
    })
}

#[cfg(unix)]
fn requests() -> std::io::Result<impl Future<Output = &'static str>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => "SIGINT",
            _ = terminate.recv() => "SIGTERM",
            _ = hangup.recv() => "SIGHUP",
        }
    })
}

#[cfg(windows)]
fn requests() -> std::io::Result<impl Future<Output = &'static str>> {
    use tokio::signal::windows::{ctrl_c, ctrl_close};
    let mut interrupt = ctrl_c()?;
    let mut close = ctrl_close()?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => "Ctrl+C",
            _ = close.recv() => "its console closed",
        }
    })
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    #[test]
    fn sigterm_ends_the_session_with_its_reason() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let watching = super::on_request(runtime.handle(), move |why| tx.send(why).unwrap());
        // Without a handler, SIGTERM ends this test process.
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), watching).await })
            .expect("the signal was not seen")
            .unwrap();
        assert_eq!(rx.recv().unwrap(), "macstream was asked to stop (SIGTERM)");
    }
}
