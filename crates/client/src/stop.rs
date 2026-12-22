//! Ending a session the ordinary way when the process is asked to stop, so it still reports.

use std::io::Read;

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
            Ok(requested) => end(format!(
                "DeskStream was asked to stop ({})",
                requested.await
            )),
            Err(error) => {
                warn!("stopping DeskStream would lose the session's report: {error}");
            }
        }
    })
}

/// Calls `close` once standard input closes, which is how the launcher's Disconnect asks: it holds
/// the pipe's other end and drops it. `close` should end the session as its own Disconnect
/// shortcut does, so the device sees an ordinary end.
pub fn on_stdin_closed(close: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    when_closed(std::io::stdin(), close)
}

fn when_closed(
    mut input: impl Read + Send + 'static,
    close: impl FnOnce() + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("deskstream-stdin".into())
        .spawn(move || {
            // A read error means the pipe broke, with the launcher gone: closing is right then too.
            if let Err(error) = std::io::copy(&mut input, &mut std::io::sink()) {
                warn!("standard input failed, so the session ends: {error}");
            }
            close();
        })?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn closing_the_pipe_ends_the_session_and_input_does_not() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        super::when_closed(reader, move || tx.send(()).unwrap()).unwrap();
        writer.write_all(b"anything\n").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        drop(writer);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("closing the pipe did not end the session");
    }

    #[cfg(unix)]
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
        assert_eq!(rx.recv().unwrap(), "DeskStream was asked to stop (SIGTERM)");
    }
}
