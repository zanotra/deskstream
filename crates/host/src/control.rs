//! The local control channel: lets `deskstream-host pair`, `status`, `unpair`, `clipboard` and
//! `keep-displays`, run
//! in a terminal or over SSH, talk to the host already running in the login session. One JSON request
//! line, one JSON reply line. Only the user running the host can reach it: on macOS it is a Unix
//! socket of mode 0600 inside a 0700 directory, on Windows a named pipe whose only access entry
//! is that user's.

use std::fmt::Display;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::Arc;

use deskstream_net::Pin;
use deskstream_net::host::Host;
use deskstream_net::store::PairedClient;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt};

#[cfg(windows)]
mod pipe;
#[cfg(unix)]
mod unix;

#[cfg(windows)]
pub use pipe::{
    bind, bind_for_user, current_user_sid, pipe_name, pipe_name_for_owner, request, serve,
};
#[cfg(unix)]
pub use unix::{bind, request, serve};

/// Where the running host takes requests: a socket's path, or a pipe's name.
#[cfg(unix)]
pub type Address = std::path::PathBuf;
#[cfg(windows)]
pub type Address = String;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Pair,
    Status,
    /// Forget a client, named or given by the start of its fingerprint.
    Unpair(String),
    /// Whether sessions with a client share the clipboard: reports it, or sets it first.
    Clipboard {
        client: String,
        share: Option<bool>,
    },
    /// Whether displays made for sessions stay when they end: reports it, or sets it first.
    KeepDisplays(Option<bool>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Pairing {
        pin: Pin,
        valid_for_secs: u64,
    },
    Status(StatusReport),
    Unpaired(PairedClient),
    /// The client as it is now, with its clipboard setting.
    Clipboard(PairedClient),
    KeepDisplays(bool),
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

/// What the host reports about itself beyond its live status, and what it lets a person set.
#[derive(Clone)]
pub struct HostInfo {
    pub host_name: String,
    pub fingerprint: String,
    pub port: u16,
    /// None on a host that cannot make displays.
    pub keep_made: Option<Arc<dyn KeepMadeDisplays>>,
}

/// Whether displays a host made for sessions stay when they end.
pub trait KeepMadeDisplays: Send + Sync {
    fn keeps(&self) -> bool;
    fn set_keep(&self, host: &Host, keep: bool) -> Result<(), String>;
}

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("deskstream Host is already running")]
    AlreadyRunning,
    #[error("deskstream Host is not running")]
    NotRunning,
    /// Another account made the channel first, so neither requests nor a host may use it.
    #[error("another account holds the control channel {0}; it is not this user's host")]
    Impostor(String),
    #[error("could not use the control channel {path}: {source}")]
    Io { path: String, source: io::Error },
    #[error("the host sent a reply this version does not understand: {0}")]
    BadReply(serde_json::Error),
}

fn io_error(path: impl Display) -> impl FnOnce(io::Error) -> ControlError {
    move |source| ControlError::Io {
        path: path.to_string(),
        source,
    }
}

async fn answer(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    host: &Host,
    info: &HostInfo,
) -> io::Result<()> {
    let (read, mut write) = tokio::io::split(stream);
    let mut line = String::new();
    tokio::io::BufReader::new(read).read_line(&mut line).await?;
    let reply = match serde_json::from_str::<Request>(&line) {
        Ok(Request::Pair) => Reply::Pairing {
            pin: host.open_pairing(),
            valid_for_secs: deskstream_net::PAIRING_WINDOW.as_secs(),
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
        Ok(Request::Clipboard { client, share }) => clipboard(host, &client, share),
        Ok(Request::KeepDisplays(keep)) => keep_displays(host, info, keep),
        Err(error) => Reply::Error(format!("unknown request: {error}")),
    };
    let mut json = serde_json::to_vec(&reply).map_err(io::Error::other)?;
    json.push(b'\n');
    write.write_all(&json).await?;
    write.shutdown().await
}

fn clipboard(host: &Host, query: &str, share: Option<bool>) -> Reply {
    let mut client = match pick(&host.paired_clients(), query) {
        Ok(client) => client,
        Err(message) => return Reply::Error(message),
    };
    if let Some(share) = share {
        let sharing = deskstream_proto::share::Sharing { clipboard: share };
        match host.set_sharing(client.fingerprint, sharing) {
            Ok(true) => client.share_clipboard = share,
            Ok(false) => return Reply::Error(format!("{} is no longer paired", client.name)),
            Err(error) => {
                return Reply::Error(format!("could not change {}: {error}", client.name));
            }
        }
    }
    Reply::Clipboard(client)
}

fn keep_displays(host: &Host, info: &HostInfo, keep: Option<bool>) -> Reply {
    let Some(made) = &info.keep_made else {
        return Reply::Error("this host cannot make displays".to_owned());
    };
    if let Some(keep) = keep
        && let Err(error) = made.set_keep(host, keep)
    {
        return Reply::Error(format!("could not change keeping displays: {error}"));
    }
    Reply::KeepDisplays(made.keeps())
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

/// Sends `request` over a connected channel and reads the reply.
fn exchange(
    mut stream: impl Read + Write,
    request: &Request,
    path: impl Display + Copy,
) -> Result<Reply, ControlError> {
    let mut json =
        serde_json::to_vec(request).map_err(|error| io_error(path)(io::Error::other(error)))?;
    json.push(b'\n');
    stream.write_all(&json).map_err(io_error(path))?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(io_error(path))?;
    serde_json::from_str(&line).map_err(ControlError::BadReply)
}

/// A host and the round trip every channel must carry, for each platform's tests.
#[cfg(test)]
mod testing {
    use std::sync::Arc;

    use deskstream_net::host::{HostPlatform, PlatformSession, SessionRequest};
    use deskstream_net::identity::Fingerprint;
    use deskstream_net::store::PairedClients;
    use deskstream_net::{AudioSink, CursorSink};
    use deskstream_proto::control::VideoFormat;

    use super::*;

    struct NoPlatform;

    impl HostPlatform for NoPlatform {
        fn formats(&self) -> Vec<VideoFormat> {
            Vec::new()
        }

        fn makes_displays(&self) -> bool {
            false
        }

        fn start_session(
            &self,
            _: &SessionRequest,
            _: CursorSink,
            _: AudioSink,
        ) -> Result<Box<dyn PlatformSession>, String> {
            Err("no capture in tests".into())
        }

        fn clipboard(&self) -> Option<Arc<dyn deskstream_net::Clipboard>> {
            None
        }

        fn lock_screen(&self) -> Result<(), String> {
            Err("no screen in tests".into())
        }

        fn received_files(&self) -> Option<deskstream_net::ReceivedFiles> {
            None
        }
    }

    const CLIENT: Fingerprint = Fingerprint([7; 32]);

    #[derive(Default)]
    struct Keeping(std::sync::atomic::AtomicBool);

    impl KeepMadeDisplays for Keeping {
        fn keeps(&self) -> bool {
            self.0.load(std::sync::atomic::Ordering::Acquire)
        }

        fn set_keep(&self, _: &Host, keep: bool) -> Result<(), String> {
            self.0.store(keep, std::sync::atomic::Ordering::Release);
            Ok(())
        }
    }

    /// A host with one paired client, "PC", made on the current runtime.
    pub fn host(dir: &std::path::Path) -> (Host, HostInfo) {
        let mut clients = PairedClients::load(dir.join("clients.json")).unwrap();
        clients.add("PC".into(), CLIENT).unwrap();
        let host = Host::new(
            "Test host".into(),
            deskstream_proto::control::Os::MacOs,
            None,
            clients,
            Arc::new(NoPlatform),
            tokio::runtime::Handle::current(),
        );
        let info = HostInfo {
            host_name: "Test host".into(),
            fingerprint: "ab:cd".into(),
            port: 7420,
            keep_made: Some(Arc::new(Keeping::default())),
        };
        (host, info)
    }

    /// Pairs, asks for the status, turns clipboard sharing off and on, turns keeping made
    /// displays on and unpairs through `send`, which carries one request to the host serving
    /// `host` and returns its reply.
    pub async fn round_trip<F>(host: &Host, send: F)
    where
        F: Fn(Request) -> Reply + Clone + Send + 'static,
    {
        let ask = |request: Request| {
            let send = send.clone();
            tokio::task::spawn_blocking(move || send(request))
        };
        let reply = ask(Request::Pair).await.unwrap();
        let Reply::Pairing {
            pin,
            valid_for_secs,
        } = reply
        else {
            panic!("{reply:?}")
        };
        assert_eq!(host.status().borrow().pairing_pin, Some(pin));
        assert_eq!(valid_for_secs, 120);

        let reply = ask(Request::Status).await.unwrap();
        let Reply::Status(report) = reply else {
            panic!("{reply:?}")
        };
        assert!(report.pairing_open);
        assert_eq!(report.session, None);
        assert_eq!(report.port, 7420);

        let shared = |reply: Reply| match reply {
            Reply::Clipboard(client) => client.share_clipboard,
            other => panic!("{other:?}"),
        };
        let clipboard = |share| Request::Clipboard {
            client: "pc".into(),
            share,
        };
        assert!(
            shared(ask(clipboard(None)).await.unwrap()),
            "on until turned off"
        );
        assert!(!shared(ask(clipboard(Some(false))).await.unwrap()));
        assert!(!host.paired_clients()[0].share_clipboard);
        assert!(shared(ask(clipboard(Some(true))).await.unwrap()));

        let keeps = |reply: Reply| match reply {
            Reply::KeepDisplays(keep) => keep,
            other => panic!("{other:?}"),
        };
        assert!(!keeps(ask(Request::KeepDisplays(None)).await.unwrap()));
        assert!(keeps(ask(Request::KeepDisplays(Some(true))).await.unwrap()));
        assert!(keeps(ask(Request::KeepDisplays(None)).await.unwrap()));

        let reply = ask(Request::Unpair("PC".into())).await.unwrap();
        assert!(matches!(reply, Reply::Unpaired(client) if client.fingerprint == CLIENT));
        assert!(host.paired_clients().is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clients_are_picked_by_name_or_fingerprint() {
        let client = |name: &str, first: u8| PairedClient {
            name: name.into(),
            fingerprint: deskstream_net::identity::Fingerprint([first; 32]),
            paired_at: 0,
            share_clipboard: true,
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
}
