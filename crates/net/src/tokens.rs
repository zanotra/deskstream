//! Address tokens, which spare a returning client a round trip. A host validates every new
//! client's address with a QUIC retry. On each connection it also gives the client a token, good
//! for one later connection from the same address, that stands in for the retry.
//!
//! They are kept in files, because the launcher runs every session as a process of its own: its
//! watches collect a token for the session that follows. A token proves an address and nothing
//! about who uses it, but it is still kept as private as the identity and never logged.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::store::{self, KnownHost};

/// How long a host takes a token it gave, and so how long one is worth keeping. A watch gets its
/// token as it connects, often days before the session that uses it, and a client that was away
/// for a weekend still has one. Longer would let more addresses that have changed hands since
/// pass for validated.
pub(crate) const LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Several times what a host sends. A token goes into the first packet of a connection, and quinn
/// gives up on the connection if one fills it.
const MAX_BYTES: usize = 256;

/// The newest token of each paired host, in a folder.
#[derive(Clone, Debug)]
pub struct Tokens {
    dir: PathBuf,
}

impl Tokens {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// A host reached at two addresses can see this client at two as well, so each has its own.
    fn path(&self, host: &KnownHost) -> PathBuf {
        let mut name = Sha256::new_with_prefix(host.fingerprint.0);
        name.update(host.address.to_ascii_lowercase());
        let name: String = name
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        self.dir.join(name)
    }

    /// For a connection to `host` that uses its token up and keeps the one it gets.
    pub(crate) async fn spend(&self, host: &KnownHost) -> Arc<dyn quinn::TokenStore> {
        let path = self.path(host);
        let taken = path.clone();
        let token = match tokio::task::spawn_blocking(move || take(&taken)).await {
            Ok(Ok(token)) => token,
            Ok(Err(error)) => {
                warn!(path = %path.display(), %error, "could not take the host's address token");
                None
            }
            Err(error) => {
                warn!(path = %path.display(), %error, "taking the host's address token crashed");
                None
            }
        };
        Arc::new(Exchange {
            token: Mutex::new(token),
            path,
        })
    }

    /// For a connection to `host` that keeps the token it gets and uses none, leaving it to one
    /// that is in a hurry.
    pub(crate) fn collect(&self, host: &KnownHost) -> Arc<dyn quinn::TokenStore> {
        Arc::new(Exchange {
            token: Mutex::new(None),
            path: self.path(host),
        })
    }
}

/// One connection's token to use, and where it keeps the next.
struct Exchange {
    token: Mutex<Option<Bytes>>,
    path: PathBuf,
}

impl quinn::TokenStore for Exchange {
    /// Called on the network's task, just as the session opens, so the disk has to wait elsewhere.
    fn insert(&self, _: &str, token: Bytes) {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(error) = keep(&path, &token) {
                warn!(path = %path.display(), %error, "could not keep the host's address token");
            }
        });
    }

    fn take(&self, _: &str) -> Option<Bytes> {
        self.token
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// Takes the token out of its file before it is used, so no other process uses it too.
fn take(path: &Path) -> io::Result<Option<Bytes>> {
    let taken = std::fs::read(path).and_then(|token| {
        std::fs::remove_file(path)?;
        Ok(token)
    });
    match taken {
        Ok(token) if token.len() > MAX_BYTES => Err(io::Error::other(format!(
            "it has {} bytes, more than {MAX_BYTES}",
            token.len()
        ))),
        Ok(token) => Ok(Some(Bytes::from(token))),
        // The host gave none, or another process was faster.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Replaces the token in `path`, and clears out those of hosts not connected to for so long that
/// they expired, such as forgotten ones.
fn keep(path: &Path, token: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    store::write_private(path, token)?;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        // Another process may have taken it since, and a clock set back makes it no older.
        let expired = entry
            .metadata()
            .and_then(|file| file.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > LIFETIME));
        if expired && let Err(error) = std::fs::remove_file(entry.path()) {
            warn!(path = %entry.path().display(), %error, "could not remove an expired address token");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::identity::Fingerprint;

    fn host(address: &str) -> KnownHost {
        KnownHost {
            name: "Host".into(),
            address: address.into(),
            fingerprint: Fingerprint([1; 32]),
        }
    }

    #[test]
    fn a_token_is_taken_once_and_by_its_own_host_and_address() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Tokens::new(dir.path().join("tokens"));
        let path = tokens.path(&host("10.0.0.5"));
        assert_eq!(take(&path).unwrap(), None);
        keep(&path, b"first").unwrap();
        keep(&path, b"newest").unwrap();
        let other = KnownHost {
            fingerprint: Fingerprint([2; 32]),
            ..host("10.0.0.5")
        };
        assert_eq!(take(&tokens.path(&other)).unwrap(), None);
        assert_eq!(take(&tokens.path(&host("10.0.0.6"))).unwrap(), None);
        assert_eq!(take(&path).unwrap(), Some(Bytes::from_static(b"newest")));
        assert_eq!(take(&path).unwrap(), None);
    }

    #[test]
    fn a_token_too_long_for_the_first_packet_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        keep(&path, &[0; MAX_BYTES + 1]).unwrap();
        assert!(take(&path).is_err());
        assert_eq!(take(&path).unwrap(), None);
    }

    #[test]
    fn expired_tokens_are_cleared_out() {
        let dir = tempfile::tempdir().unwrap();
        let (forgotten, recent) = (dir.path().join("forgotten"), dir.path().join("recent"));
        for (path, age) in [(&forgotten, LIFETIME * 2), (&recent, LIFETIME / 2)] {
            keep(path, b"token").unwrap();
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        }
        keep(&dir.path().join("new"), b"token").unwrap();
        assert!(!forgotten.exists());
        assert!(recent.exists());
    }

    #[cfg(unix)]
    #[test]
    fn only_this_user_can_read_a_token() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        keep(&path, b"token").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
