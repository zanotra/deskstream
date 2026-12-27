//! What each side remembers about the other after pairing: the host keeps the clients it paired
//! with, the client keeps the hosts it can reach and the fingerprint each one must present.

use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use directories::ProjectDirs;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use deskstream_proto::share::Sharing;

use crate::identity::Fingerprint;
use crate::{pairing, transport};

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

#[derive(Debug, thiserror::Error)]
pub enum AppDirsError {
    #[error("could not find this user's app data folder")]
    NotFound,
    #[error(
        "could not move {} to {}: {source}. Quit any macstream still running and start again",
        from.display(),
        to.display()
    )]
    Move {
        from: PathBuf,
        to: PathBuf,
        source: io::Error,
    },
}

/// Where this user's data lives, once the folder from before the rename has moved there. A move
/// that fails is an error rather than a fresh folder, whose new identity would lose every pairing.
pub fn app_dirs() -> Result<ProjectDirs, AppDirsError> {
    let new = ProjectDirs::from("com", "zanotra", "deskstream").ok_or(AppDirsError::NotFound)?;
    let old = ProjectDirs::from("com", "zanotra", crate::renamed::OLD_NAME)
        .ok_or(AppDirsError::NotFound)?;
    crate::renamed::move_data(old.data_dir(), new.data_dir()).map_err(|source| {
        AppDirsError::Move {
            from: old.data_dir().to_owned(),
            to: new.data_dir().to_owned(),
            source,
        }
    })?;
    Ok(new)
}

pub const PAIRED_CLIENTS_FILE: &str = "paired-clients.json";

/// Where this device keeps its single shared TLS identity (used for both client and host roles).
///
/// With no override, uses `app_dirs().data_dir()`, which is already where existing macOS host
/// identities and Windows client identities live so upgrades preserve existing pairings.
pub fn identity_dir(data_dir_override: Option<&Path>) -> Result<PathBuf, AppDirsError> {
    if let Some(dir) = data_dir_override {
        return Ok(dir.to_owned());
    }
    Ok(app_dirs()?.data_dir().to_owned())
}

/// Where the host keeps its paired clients and macOS display state.
///
/// With no override, preserves the existing per-OS paths so upgrades keep existing pairings:
/// - macOS: `~/Library/Application Support/com.zanotra.deskstream/`
/// - Windows: `%APPDATA%\zanotra\deskstream\data\host\`
///
/// With a `--data-dir` override, keeps host files in `<dir>/host` apart from client files.
pub fn host_data_dir(data_dir_override: Option<&Path>) -> Result<PathBuf, AppDirsError> {
    if let Some(dir) = data_dir_override {
        return Ok(dir.join("host"));
    }
    let dirs = app_dirs()?;
    if cfg!(target_os = "macos") {
        Ok(dirs.data_dir().to_owned())
    } else {
        Ok(dirs.data_dir().join("host"))
    }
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
}

impl KnownHost {
    /// The address that reaches this host at `ip`, on the port it is known by. None when it is
    /// known by a name, which follows the host by itself, or by that very address. A link-local
    /// address is no use without the interface it belongs to.
    pub fn at(&self, ip: IpAddr) -> Option<String> {
        let ip = ip.to_canonical();
        let known = transport::literal(&self.address)?;
        if known.ip().to_canonical() == ip
            || matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local())
        {
            return None;
        }
        pairing::peer_address(ip, known.port())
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
    pub fn add(&mut self, host: KnownHost) -> Result<(), StoreError> {
        let mut hosts = self.hosts.clone();
        hosts.retain(|known| !known.address.eq_ignore_ascii_case(&host.address));
        hosts.push(host);
        replace(&self.path, &mut self.hosts, hosts)
    }

    /// Records a host for automatic mutual pairing, replacing any earlier entry with the same
    /// address or fingerprint so a device whose IP changed does not leave a duplicate behind.
    pub fn upsert_peer(&mut self, host: KnownHost) -> Result<(), StoreError> {
        let mut hosts = self.hosts.clone();
        hosts.retain(|known| {
            !known.address.eq_ignore_ascii_case(&host.address)
                && known.fingerprint != host.fingerprint
        });
        hosts.push(host);
        replace(&self.path, &mut self.hosts, hosts)
    }

    /// Records that `host` is now reached at `address`. Returns whether it was recorded: not for a
    /// host forgotten or paired again meanwhile, nor over another entry with that address.
    pub fn relocate(&mut self, host: &KnownHost, address: &str) -> Result<bool, StoreError> {
        let mut hosts = self.hosts.clone();
        if hosts
            .iter()
            .any(|known| known.address.eq_ignore_ascii_case(address))
        {
            return Ok(false);
        }
        let Some(moved) = hosts.iter_mut().find(|known| {
            known.fingerprint == host.fingerprint
                && known.address.eq_ignore_ascii_case(&host.address)
        }) else {
            return Ok(false);
        };
        moved.address = address.to_owned();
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

    /// Forgets every entry matching `fingerprint` and returns their addresses.
    pub fn remove_by_fingerprint(
        &mut self,
        fingerprint: Fingerprint,
    ) -> Result<Vec<String>, StoreError> {
        let removed: Vec<String> = self
            .hosts
            .iter()
            .filter(|known| known.fingerprint == fingerprint)
            .map(|known| known.address.clone())
            .collect();
        if removed.is_empty() {
            return Ok(removed);
        }
        let mut hosts = self.hosts.clone();
        hosts.retain(|known| known.fingerprint != fingerprint);
        replace(&self.path, &mut self.hosts, hosts)?;
        Ok(removed)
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
    fn upsert_peer_replaces_stale_address_and_remove_by_fingerprint_clears_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        let mut hosts = KnownHosts::load(path.clone()).unwrap();
        let fp_a = Fingerprint([10; 32]);
        let fp_b = Fingerprint([20; 32]);
        hosts
            .upsert_peer(KnownHost {
                name: "PC".into(),
                address: "10.0.0.10".into(),
                fingerprint: fp_a,
            })
            .unwrap();
        hosts
            .upsert_peer(KnownHost {
                name: "PC".into(),
                address: "10.0.0.11".into(),
                fingerprint: fp_a,
            })
            .unwrap();
        hosts
            .add(KnownHost {
                name: "Mac".into(),
                address: "10.0.0.20".into(),
                fingerprint: fp_b,
            })
            .unwrap();
        assert_eq!(hosts.list().len(), 2);
        assert_eq!(hosts.find("PC").unwrap().address, "10.0.0.11");

        let removed = hosts.remove_by_fingerprint(fp_a).unwrap();
        assert_eq!(removed, vec!["10.0.0.11"]);
        assert_eq!(hosts.list().len(), 1);
        assert_eq!(hosts.list()[0].fingerprint, fp_b);
        assert!(hosts.remove_by_fingerprint(fp_a).unwrap().is_empty());
    }

    #[test]
    fn a_host_known_by_ip_is_found_at_another_on_the_same_port() {
        let at = |address: &str, ip: &str| {
            KnownHost {
                name: "Mac".into(),
                address: address.into(),
                fingerprint: Fingerprint([1; 32]),
            }
            .at(ip.parse().unwrap())
        };
        assert_eq!(
            at("10.0.0.5", "::ffff:10.0.0.6").as_deref(),
            Some("10.0.0.6")
        );
        assert_eq!(
            at("10.0.0.5:9000", "10.0.0.6").as_deref(),
            Some("10.0.0.6:9000")
        );
        assert_eq!(
            at("[fd00::1]:9000", "fd00::2").as_deref(),
            Some("[fd00::2]:9000")
        );
        assert_eq!(at("10.0.0.5", "10.0.0.5"), None);
        assert_eq!(at("mac.local", "10.0.0.6"), None);
        assert_eq!(at("10.0.0.5", "fe80::1"), None);
    }

    #[test]
    fn relocating_keeps_the_pairing_and_never_takes_an_address() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        let mut hosts = KnownHosts::load(path.clone()).unwrap();
        let host = |address: &str, id| KnownHost {
            name: "Mac".into(),
            address: address.into(),
            fingerprint: Fingerprint([id; 32]),
        };
        let mac = host("10.0.0.5", 1);
        hosts.add(mac.clone()).unwrap();
        hosts.add(host("10.0.0.7", 2)).unwrap();
        assert!(!hosts.relocate(&mac, "10.0.0.7").unwrap());
        assert!(!hosts.relocate(&host("10.0.0.5", 3), "10.0.0.6").unwrap());
        assert!(hosts.relocate(&mac, "10.0.0.6").unwrap());
        assert_eq!(
            KnownHosts::load(path).unwrap().list(),
            [host("10.0.0.6", 1), host("10.0.0.7", 2)]
        );
    }

    #[test]
    fn sharing_is_on_for_old_records_and_kept_per_client() {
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
