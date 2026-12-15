//! What the launcher remembers between runs: its settings and when each Mac was last used. It
//! lives beside the client's identity and paired hosts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Remembered {
    /// Start each session with the stats overlay showing.
    pub show_stats: bool,
    /// Seconds since the Unix epoch when a session with each address last ran.
    last_used: BTreeMap<String, u64>,
}

impl Remembered {
    pub fn last_used(&self, address: &str) -> Option<SystemTime> {
        self.last_used
            .get(&address.to_ascii_lowercase())
            .map(|seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(*seconds))
    }

    pub fn used(&mut self, address: &str, at: SystemTime) {
        let seconds = at
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.last_used.insert(address.to_ascii_lowercase(), seconds);
    }

    pub fn forget(&mut self, address: &str) {
        self.last_used.remove(&address.to_ascii_lowercase());
    }
}

/// The file `Remembered` is kept in.
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join("launcher.json"),
        }
    }

    /// The remembered state, or the defaults when there is none yet.
    pub fn load(&self) -> Result<Remembered> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("could not read {}", self.path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Remembered::default()),
            Err(error) => {
                Err(error).with_context(|| format!("could not open {}", self.path.display()))
            }
        }
    }

    /// Writes beside the file and renames over it, so a crash never leaves half a file.
    pub fn save(&self, remembered: &Remembered) -> Result<()> {
        let text = serde_json::to_string_pretty(remembered).context("could not encode settings")?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("could not create {}", dir.display()))?;
        }
        let partial = self.path.with_extension("json.partial");
        std::fs::write(&partial, text + "\n")
            .with_context(|| format!("could not write {}", partial.display()))?;
        std::fs::rename(&partial, &self.path)
            .with_context(|| format!("could not replace {}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn settings_and_last_use_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        assert_eq!(store.load().unwrap(), Remembered::default());
        let mut remembered = Remembered {
            show_stats: true,
            ..Remembered::default()
        };
        let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_765_000_000);
        remembered.used("Studio.local", when);
        store.save(&remembered).unwrap();
        let loaded = store.load().unwrap();
        assert!(loaded.show_stats);
        assert_eq!(loaded.last_used("studio.local"), Some(when));
    }

    #[test]
    fn an_unreadable_file_is_an_error_not_silent_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("launcher.json"), "{ not json").unwrap();
        let error = Store::new(dir.path()).load().unwrap_err();
        assert!(format!("{error:#}").contains("launcher.json"), "{error:#}");
    }
}
