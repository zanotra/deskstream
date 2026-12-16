//! What each side remembers about the other after pairing: the host keeps the clients it paired
//! with, the client keeps the hosts it can reach and the fingerprint each one must present.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use macstream_proto::share::Sharing;

use crate::identity::Fingerprint;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("could not read or write {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{path} is not valid: {source}")]
    Corrupt {
        path: PathBuf,
        source: serde_json::Error,
    },
}

/// Writes `contents` so that only the current user can read it, replacing the file atomically so
/// a crash never leaves half a store behind.
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut temp = tempfile_in(dir, path)?;
    temp.1.write_all(contents)?;
    temp.1.sync_all()?;
    std::fs::rename(&temp.0, path)
}

fn tempfile_in(dir: &Path, target: &Path) -> io::Result<(PathBuf, std::fs::File)> {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("store");
    let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // On Windows the file inherits the ACL of the per-user application data directory.
    Ok((temp.clone(), options.open(&temp)?))
}

/// Reads a JSON file, or the default when there is none yet.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> Result<T, StoreError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|source| StoreError::Corrupt {
            path: path.to_owned(),
            source,
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(source) => Err(StoreError::Io {
            path: path.to_owned(),
            source,
        }),
    }
}

/// Writes a JSON file that only the current user can read, creating its directory.
pub fn save<T: Serialize>(path: &Path, value: &T) -> Result<(), StoreError> {
    let io_error = |source| StoreError::Io {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io_error)?;
    }
    let json = serde_json::to_vec_pretty(value).map_err(|source| StoreError::Corrupt {
        path: path.to_owned(),
        source,
    })?;
    write_private(path, &json).map_err(io_error)
}

/// Saves `new` and only then makes it the list in memory, so the two never disagree.
fn replace<T: Serialize>(path: &Path, list: &mut Vec<T>, new: Vec<T>) -> Result<(), StoreError> {
    save(path, &new)?;
    *list = new;
    Ok(())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClient {
    pub name: String,
    pub fingerprint: Fingerprint,
    pub paired_at: u64,
    /// Whether sessions with this client share the clipboard, as far as the host is concerned.
    #[serde(default = "on")]
    pub share_clipboard: bool,
}

/// Sharing is on for a machine until someone turns it off, including for one paired before
/// sharing existed.
fn on() -> bool {
    true
}

impl PairedClient {
    pub fn sharing(&self) -> Sharing {
        Sharing {
            clipboard: self.share_clipboard,
        }
    }
}

/// The clients a host accepts sessions from.
#[derive(Debug)]
pub struct PairedClients {
    path: PathBuf,
    clients: Vec<PairedClient>,
}

impl PairedClients {
    pub fn load(path: PathBuf) -> Result<Self, StoreError> {
        let clients = load(&path)?;
        Ok(Self { path, clients })
    }

    pub fn find(&self, fingerprint: Fingerprint) -> Option<&PairedClient> {
        self.clients
            .iter()
            .find(|client| client.fingerprint == fingerprint)
    }

    pub fn list(&self) -> &[PairedClient] {
        &self.clients
    }

    /// Records a client, replacing an earlier pairing of the same certificate and keeping what
    /// it shared.
    pub fn add(&mut self, name: String, fingerprint: Fingerprint) -> Result<(), StoreError> {
        let share_clipboard = self
            .find(fingerprint)
            .is_none_or(|earlier| earlier.share_clipboard);
        let mut clients = self.clients.clone();
        clients.retain(|client| client.fingerprint != fingerprint);
        clients.push(PairedClient {
            name,
            fingerprint,
            paired_at: now_unix(),
            share_clipboard,
        });
        replace(&self.path, &mut self.clients, clients)
    }

    /// Sets what sessions with a client share. Returns whether the client is paired.
    pub fn set_sharing(
        &mut self,
        fingerprint: Fingerprint,
        sharing: Sharing,
    ) -> Result<bool, StoreError> {
        if self.find(fingerprint).is_none() {
            return Ok(false);
        }
        let mut clients = self.clients.clone();
        for client in &mut clients {
            if client.fingerprint == fingerprint {
                client.share_clipboard = sharing.clipboard;
            }
        }
        replace(&self.path, &mut self.clients, clients)?;
        Ok(true)
    }

    pub fn remove(&mut self, fingerprint: Fingerprint) -> Result<bool, StoreError> {
        if self.find(fingerprint).is_none() {
            return Ok(false);
        }
        let mut clients = self.clients.clone();
        clients.retain(|client| client.fingerprint != fingerprint);
        replace(&self.path, &mut self.clients, clients)?;
        Ok(true)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LookupError {
    #[error("no paired host is called or reached at {0}")]
    NotFound(String),
    #[error("several paired hosts are called {name}; use an address: {}", addresses.join(", "))]
    Ambiguous {
        name: String,
        addresses: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownHost {
    /// The name the host gave when pairing.
    pub name: String,
    /// What the user typed to reach it: a hostname or IP, with or without a port.
    pub address: String,
    pub fingerprint: Fingerprint,
    /// Whether sessions with this host share the clipboard, as far as this client is concerned.
    #[serde(default = "on")]
    pub share_clipboard: bool,
}

impl KnownHost {
    pub fn sharing(&self) -> Sharing {
        Sharing {
            clipboard: self.share_clipboard,
        }
    }
}

/// The hosts a client has paired with.
#[derive(Debug)]
pub struct KnownHosts {
    path: PathBuf,
    hosts: Vec<KnownHost>,
}

impl KnownHosts {
    pub fn load(path: PathBuf) -> Result<Self, StoreError> {
        let hosts = load(&path)?;
        Ok(Self { path, hosts })
    }

    /// Finds a host by the address used to pair with it or by its name, ignoring case. Two hosts
    /// can share a name, and then only an address picks one.
    pub fn find(&self, address_or_name: &str) -> Result<&KnownHost, LookupError> {
        if let Some(host) = self
            .hosts
            .iter()
            .find(|host| host.address.eq_ignore_ascii_case(address_or_name))
        {
            return Ok(host);
        }
        let mut named = self
            .hosts
            .iter()
            .filter(|host| host.name.eq_ignore_ascii_case(address_or_name));
        match (named.next(), named.next()) {
            (Some(host), None) => Ok(host),
            (None, _) => Err(LookupError::NotFound(address_or_name.to_owned())),
            (Some(first), Some(second)) => {
                let mut addresses = vec![first.address.clone(), second.address.clone()];
                addresses.extend(named.map(|host| host.address.clone()));
                Err(LookupError::Ambiguous {
                    name: address_or_name.to_owned(),
                    addresses,
                })
            }
        }
    }

    pub fn list(&self) -> &[KnownHost] {
        &self.hosts
    }

    /// Records a host, replacing an earlier entry for the same address.
    pub fn add(&mut self, mut host: KnownHost) -> Result<(), StoreError> {
        // Pairing the same machine again, at any address, keeps what it shared.
        if let Some(earlier) = self
            .hosts
            .iter()
            .find(|known| known.fingerprint == host.fingerprint)
        {
            host.share_clipboard = earlier.share_clipboard;
        }
        let mut hosts = self.hosts.clone();
        hosts.retain(|known| !known.address.eq_ignore_ascii_case(&host.address));
        hosts.push(host);
        replace(&self.path, &mut self.hosts, hosts)
    }

    /// Sets what sessions with a host share, at every address it is paired at. Returns whether
    /// it is paired.
    pub fn set_sharing(
        &mut self,
        fingerprint: Fingerprint,
        sharing: Sharing,
    ) -> Result<bool, StoreError> {
        if !self
            .hosts
            .iter()
            .any(|host| host.fingerprint == fingerprint)
        {
            return Ok(false);
        }
        let mut hosts = self.hosts.clone();
        for host in &mut hosts {
            if host.fingerprint == fingerprint {
                host.share_clipboard = sharing.clipboard;
            }
        }
        replace(&self.path, &mut self.hosts, hosts)?;
        Ok(true)
    }

    /// Forgets the host paired at `address`. Returns whether there was one.
    pub fn remove(&mut self, address: &str) -> Result<bool, StoreError> {
        let mut hosts = self.hosts.clone();
        hosts.retain(|known| !known.address.eq_ignore_ascii_case(address));
        if hosts.len() == self.hosts.len() {
            return Ok(false);
        }
        replace(&self.path, &mut self.hosts, hosts)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_save_changes_nothing_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        let mut clients = PairedClients::load(path.clone()).unwrap();
        clients.add("kept".into(), Fingerprint([1; 32])).unwrap();
        // A directory where the file should be makes every save fail.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(clients.add("new".into(), Fingerprint([2; 32])).is_err());
        assert!(clients.remove(Fingerprint([1; 32])).is_err());
        let names: Vec<_> = clients.list().iter().map(|client| &client.name).collect();
        assert_eq!(names, ["kept"]);
    }

    #[test]
    fn paired_clients_survive_reload_and_replace_by_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("clients.json");
        let fingerprint = Fingerprint([7; 32]);
        let mut clients = PairedClients::load(path.clone()).unwrap();
        clients.add("first".into(), fingerprint).unwrap();
        clients.add("renamed".into(), fingerprint).unwrap();
        let reloaded = PairedClients::load(path).unwrap();
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.find(fingerprint).unwrap().name, "renamed");
    }

    #[test]
    fn known_hosts_are_found_by_address_or_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut hosts = KnownHosts::load(dir.path().join("hosts.json")).unwrap();
        hosts
            .add(KnownHost {
                name: "Studio Mac".into(),
                address: "10.0.0.5".into(),
                fingerprint: Fingerprint([1; 32]),
                share_clipboard: true,
            })
            .unwrap();
        assert!(hosts.find("10.0.0.5").is_ok());
        assert!(hosts.find("studio mac").is_ok());
        assert!(!hosts.remove("10.0.0.9").unwrap());
        assert!(matches!(
            hosts.find("elsewhere"),
            Err(LookupError::NotFound(_))
        ));
        hosts
            .add(KnownHost {
                name: "Studio Mac".into(),
                address: "10.0.0.6".into(),
                fingerprint: Fingerprint([3; 32]),
                share_clipboard: true,
            })
            .unwrap();
        assert!(
            matches!(hosts.find("Studio Mac"), Err(LookupError::Ambiguous { addresses, .. }) if addresses.len() == 2),
            "a shared name picks neither host"
        );
        assert_eq!(
            hosts.find("10.0.0.6").unwrap().fingerprint,
            Fingerprint([3; 32])
        );
        assert!(hosts.remove("10.0.0.6").unwrap());
        let reloaded = KnownHosts::load(dir.path().join("hosts.json")).unwrap();
        assert!(reloaded.find("Studio Mac").is_ok(), "the other host stays");
    }

    #[test]
    fn sharing_is_on_for_old_records_and_kept_per_machine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        let fingerprint = Fingerprint([4; 32]);
        // A record from before sharing existed.
        let old = format!(
            r#"[{{ "name": "pc", "fingerprint": {}, "paired_at": 1 }}]"#,
            serde_json::to_string(&fingerprint).unwrap()
        );
        std::fs::write(&path, old).unwrap();
        let mut clients = PairedClients::load(path.clone()).unwrap();
        assert!(clients.find(fingerprint).unwrap().sharing().clipboard);
        assert!(clients.set_sharing(fingerprint, Sharing::NONE).unwrap());
        assert!(
            !clients
                .set_sharing(Fingerprint([5; 32]), Sharing::NONE)
                .unwrap()
        );
        let reloaded = PairedClients::load(path).unwrap();
        assert_eq!(reloaded.find(fingerprint).unwrap().sharing(), Sharing::NONE);
        clients.add("pc".into(), fingerprint).unwrap();
        assert_eq!(
            clients.find(fingerprint).unwrap().sharing(),
            Sharing::NONE,
            "pairing again turned sharing back on"
        );

        let mut hosts = KnownHosts::load(dir.path().join("hosts.json")).unwrap();
        hosts
            .add(KnownHost {
                name: "Mac".into(),
                address: "mac.local".into(),
                fingerprint,
                share_clipboard: true,
            })
            .unwrap();
        assert!(hosts.set_sharing(fingerprint, Sharing::NONE).unwrap());
        assert!(
            !hosts
                .set_sharing(Fingerprint([5; 32]), Sharing::NONE)
                .unwrap()
        );
        let reloaded = KnownHosts::load(dir.path().join("hosts.json")).unwrap();
        assert_eq!(reloaded.find("mac.local").unwrap().sharing(), Sharing::NONE);
        let mac = |address: &str, fingerprint| KnownHost {
            name: "Mac".into(),
            address: address.into(),
            fingerprint,
            share_clipboard: true,
        };
        hosts.add(mac("mac.local", fingerprint)).unwrap();
        assert_eq!(hosts.find("mac.local").unwrap().sharing(), Sharing::NONE);
        hosts.add(mac("10.0.0.5", fingerprint)).unwrap();
        assert_eq!(hosts.find("10.0.0.5").unwrap().sharing(), Sharing::NONE);
        // It holds at every address of the same machine.
        hosts
            .set_sharing(fingerprint, Sharing { clipboard: true })
            .unwrap();
        assert!(hosts.find("10.0.0.5").unwrap().sharing().clipboard);
        assert!(hosts.find("mac.local").unwrap().sharing().clipboard);
        hosts.set_sharing(fingerprint, Sharing::NONE).unwrap();
        // Another machine at the address starts from the default.
        hosts.add(mac("mac.local", Fingerprint([6; 32]))).unwrap();
        assert!(hosts.find("mac.local").unwrap().sharing().clipboard);
    }

    #[cfg(unix)]
    #[test]
    fn stores_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        PairedClients::load(path.clone())
            .unwrap()
            .add("a".into(), Fingerprint([2; 32]))
            .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
