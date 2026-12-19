//! The control channel on macOS: a Unix socket in the host's data directory.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use deskstream_net::host::Host;
use tokio::net::UnixListener;
use tracing::debug;

use super::{ControlError, HostInfo, Reply, Request, answer, exchange, io_error};

/// Binds the control socket, refusing when another host answers on it and replacing a socket
/// file a crashed host left behind. Must run inside a tokio runtime.
pub fn bind(path: &Path) -> Result<UnixListener, ControlError> {
    let display = path.display();
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(ControlError::AlreadyRunning);
        }
        std::fs::remove_file(path).map_err(io_error(&display))?;
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io_error(dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(io_error(dir.display()))?;
    }
    let listener = UnixListener::bind(path).map_err(io_error(&display))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(io_error(&display))?;
    Ok(listener)
}

pub async fn serve(listener: UnixListener, host: Host, info: HostInfo) {
    while let Ok((stream, _)) = listener.accept().await {
        let host = host.clone();
        let info = info.clone();
        tokio::spawn(async move {
            if let Err(error) = answer(stream, &host, &info).await {
                debug!(%error, "control connection failed");
            }
        });
    }
}

/// Sends one request to the running host and waits for its reply.
pub fn request(path: &Path, request: Request) -> Result<Reply, ControlError> {
    let display = path.display();
    let stream = UnixStream::connect(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ControlError::NotRunning,
        _ => io_error(&display)(error),
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(io_error(&display))?;
    exchange(stream, &request, &display)
}

#[cfg(test)]
mod tests {
    use super::super::testing;
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn pair_and_status_over_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run").join("control.sock");
        let (host, info) = testing::host(dir.path());
        let listener = bind(&path).unwrap();
        tokio::spawn(serve(listener, host.clone(), info));

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(matches!(bind(&path), Err(ControlError::AlreadyRunning)));

        testing::round_trip(&host, move |sent| request(&path, sent).unwrap()).await;
    }

    #[test]
    fn a_missing_host_is_not_running() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            request(&dir.path().join("control.sock"), Request::Status),
            Err(ControlError::NotRunning)
        ));
    }

    #[tokio::test]
    async fn a_stale_socket_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        bind(&path).unwrap();
    }
}
