//! The local control socket: lets `macstream-host pair`, `status` and `unpair`, run in a
//! terminal or over SSH, talk to the host already running in the login session. One JSON request
//! line, one JSON reply line. The socket is mode 0600 inside a 0700 directory, so only the user
//! running the host can reach it.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use macstream_net::Pin;
use macstream_net::host::Host;
use macstream_net::store::PairedClient;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tracing::debug;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Pair,
    Status,
    /// Forget a client, named or given by the start of its fingerprint.
    Unpair(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Pairing { pin: Pin, valid_for_secs: u64 },
    Status(StatusReport),
    Unpaired(PairedClient),
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    pub host_name: String,
    pub fingerprint: String,
    pub port: u16,
    pub session: Option<String>,
    pub pairing_open: bool,
    pub paired: Vec<PairedClient>,
}

/// What the host reports about itself beyond its live status.
#[derive(Clone, Debug)]
pub struct HostInfo {
    pub host_name: String,
    pub fingerprint: String,
    pub port: u16,
}

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("macstream Host is already running")]
    AlreadyRunning,
    #[error("macstream Host is not running")]
    NotRunning,
    #[error("could not use the control socket {path}: {source}")]
    Io { path: String, source: io::Error },
    #[error("the host sent a reply this version does not understand: {0}")]
    BadReply(serde_json::Error),
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> ControlError + '_ {
    move |source| ControlError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Binds the control socket, refusing when another host answers on it and replacing a socket
/// file a crashed host left behind. Must run inside a tokio runtime.
pub fn bind(path: &Path) -> Result<UnixListener, ControlError> {
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(ControlError::AlreadyRunning);
        }
        std::fs::remove_file(path).map_err(io_error(path))?;
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io_error(dir))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(io_error(dir))?;
    }
    let listener = UnixListener::bind(path).map_err(io_error(path))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(io_error(path))?;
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

async fn answer(stream: tokio::net::UnixStream, host: &Host, info: &HostInfo) -> io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    tokio::io::BufReader::new(read).read_line(&mut line).await?;
    let reply = match serde_json::from_str::<Request>(&line) {
        Ok(Request::Pair) => Reply::Pairing {
            pin: host.open_pairing(),
            valid_for_secs: macstream_net::PAIRING_WINDOW.as_secs(),
        },
        Ok(Request::Status) => {
            let status = host.status().borrow().clone();
            Reply::Status(StatusReport {
                host_name: info.host_name.clone(),
                fingerprint: info.fingerprint.clone(),
                port: info.port,
                session: status.session.map(|client| client.name),
                pairing_open: status.pairing_pin.is_some(),
                paired: host.paired_clients(),
            })
        }
        Ok(Request::Unpair(query)) => match pick(&host.paired_clients(), &query) {
            Ok(client) => match host.unpair(client.fingerprint) {
                Ok(_) => Reply::Unpaired(client),
                Err(error) => Reply::Error(format!("could not forget {}: {error}", client.name)),
            },
            Err(message) => Reply::Error(message),
        },
        Err(error) => Reply::Error(format!("unknown request: {error}")),
    };
    let mut json = serde_json::to_vec(&reply).map_err(io::Error::other)?;
    json.push(b'\n');
    write.write_all(&json).await?;
    write.shutdown().await
}

/// Finds the one client a person means, by the start of a fingerprint as `status` prints it or
/// else by name, ignoring case. Names are chosen by the client, so text shaped like a fingerprint
/// is only ever matched against fingerprints; otherwise a PC could name itself after another's.
fn pick(clients: &[PairedClient], query: &str) -> Result<PairedClient, String> {
    let query = query.trim();
    let prefix = query.to_ascii_lowercase();
    let is_fingerprint = prefix.len() >= 5
        && prefix.contains(':')
        && prefix
            .bytes()
            .all(|byte| byte == b':' || byte.is_ascii_hexdigit());
    let matches: Vec<&PairedClient> = if is_fingerprint {
        clients
            .iter()
            .filter(|client| client.fingerprint.to_string().starts_with(&prefix))
            .collect()
    } else {
        clients
            .iter()
            .filter(|client| client.name.eq_ignore_ascii_case(query))
            .collect()
    };
    match matches.as_slice() {
        [client] => Ok((*client).clone()),
        [] => Err(format!(
            "no paired client is called or has a fingerprint starting {query}"
        )),
        several => Err(format!(
            "several paired clients match {query}; use a fingerprint: {}",
            several
                .iter()
                .map(|client| client.fingerprint.short())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Sends one request to the running host and waits for its reply.
pub fn request(path: &Path, request: Request) -> Result<Reply, ControlError> {
    let mut stream = UnixStream::connect(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ControlError::NotRunning,
        _ => io_error(path)(error),
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(io_error(path))?;
    let mut json =
        serde_json::to_vec(&request).map_err(|error| io_error(path)(io::Error::other(error)))?;
    json.push(b'\n');
    stream.write_all(&json).map_err(io_error(path))?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(io_error(path))?;
    serde_json::from_str(&line).map_err(ControlError::BadReply)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use macstream_net::FrameSink;
    use macstream_net::host::{HostPlatform, PlatformSession, StreamRequest};
    use macstream_net::store::PairedClients;

    use super::*;

    struct NoPlatform;

    impl HostPlatform for NoPlatform {
        fn formats(&self) -> Vec<macstream_proto::control::VideoFormat> {
            Vec::new()
        }

        fn start_session(
            &self,
            _: &StreamRequest,
            _: FrameSink,
            _: macstream_net::CursorSink,
            _: macstream_net::AudioSink,
        ) -> Result<Box<dyn PlatformSession>, String> {
            Err("no capture in tests".into())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pair_and_status_over_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run").join("control.sock");
        let fingerprint = macstream_net::identity::Fingerprint([7; 32]);
        let mut clients = PairedClients::load(dir.path().join("clients.json")).unwrap();
        clients.add("PC".into(), fingerprint).unwrap();
        let host = Host::new(
            "Test Mac".into(),
            None,
            clients,
            Arc::new(NoPlatform),
            tokio::runtime::Handle::current(),
        );
        let info = HostInfo {
            host_name: "Test Mac".into(),
            fingerprint: "ab:cd".into(),
            port: 7420,
        };
        let listener = bind(&path).unwrap();
        tokio::spawn(serve(listener, host.clone(), info));

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(matches!(bind(&path), Err(ControlError::AlreadyRunning)));

        let socket = path.clone();
        let reply = tokio::task::spawn_blocking(move || request(&socket, Request::Pair).unwrap())
            .await
            .unwrap();
        let Reply::Pairing {
            pin,
            valid_for_secs,
        } = reply
        else {
            panic!("{reply:?}")
        };
        assert_eq!(host.status().borrow().pairing_pin, Some(pin));
        assert_eq!(valid_for_secs, 120);

        let socket = path.clone();
        let reply = tokio::task::spawn_blocking(move || request(&socket, Request::Status).unwrap())
            .await
            .unwrap();
        let Reply::Status(report) = reply else {
            panic!("{reply:?}")
        };
        assert!(report.pairing_open);
        assert_eq!(report.session, None);
        assert_eq!(report.port, 7420);

        let socket = path.clone();
        let reply = tokio::task::spawn_blocking(move || {
            request(&socket, Request::Unpair("PC".into())).unwrap()
        })
        .await
        .unwrap();
        assert!(matches!(reply, Reply::Unpaired(client) if client.fingerprint == fingerprint));
        assert!(host.paired_clients().is_empty());
    }

    #[test]
    fn clients_are_picked_by_name_or_fingerprint() {
        let client = |name: &str, first: u8| PairedClient {
            name: name.into(),
            fingerprint: macstream_net::identity::Fingerprint([first; 32]),
            paired_at: 0,
        };
        let clients = [
            client("Desk", 0xab),
            client("Desk", 0xcd),
            client("Laptop", 0xef),
        ];
        assert_eq!(pick(&clients, "laptop").unwrap().name, "Laptop");
        assert_eq!(
            pick(&clients, "CD:CD").unwrap().fingerprint,
            clients[1].fingerprint
        );
        let several = pick(&clients, "Desk").unwrap_err();
        assert!(
            several.contains("ab:ab") && several.contains("cd:cd"),
            "{several}"
        );
        assert!(pick(&clients, "ab").is_err());
        let impostor = pick(&clients, "ef:ef:ef").unwrap();
        assert_eq!(
            impostor.name, "Laptop",
            "a name never shadows a fingerprint"
        );
        assert!(pick(&clients, "Studio").is_err());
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
