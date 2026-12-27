//! What the launcher remembers between runs: when each device was last used, what kind of
//! machine it is and how its last session streamed. It lives beside the client's identity,
//! paired hosts and settings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use deskstream_proto::control::{Machine, StreamInfo, VideoFormat};
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Remembered {
    /// Seconds since the Unix epoch when a session with each address last ran.
    last_used: BTreeMap<String, u64>,
    /// What each address told the launcher about itself, so its card shows it before it answers.
    #[serde(default)]
    hosts: BTreeMap<String, Notes>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Notes {
    /// The kind of machine its last presence named.
    pub machine: Option<Machine>,
    /// How its last session from this PC streamed.
    #[serde(deserialize_with = "stream_or_none")]
    pub stream: Option<Format>,
}

/// A remembered stream in a shape this launcher cannot read, such as an older launcher's, is
/// dropped rather than making the whole file unreadable: the next session writes it again.
fn stream_or_none<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Format>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stream {
        Known(Format),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Option::<Stream>::deserialize(deserializer)? {
        Some(Stream::Known(format)) => Some(format),
        Some(Stream::Other(_)) | None => None,
    })
}

/// A session's stream as the launcher keeps it: its own copy, so the wire type can change shape
/// without making the file unreadable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Format {
    pub video: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl From<StreamInfo> for Format {
    fn from(stream: StreamInfo) -> Self {
        Self {
            video: stream.format,
            width: stream.width,
            height: stream.height,
            fps: stream.fps,
        }
    }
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

    /// The address a session last ran with.
    pub fn last_address(&self) -> Option<&str> {
        self.last_used
            .iter()
            .max_by_key(|(_, seconds)| **seconds)
            .map(|(address, _)| address.as_str())
    }

    pub fn notes(&self, address: &str) -> Notes {
        self.hosts
            .get(&address.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default()
    }

    /// Records the kind of machine at `address`, and says whether that changed what is kept.
    pub fn saw_machine(&mut self, address: &str, machine: Option<Machine>) -> bool {
        let notes = self.hosts.entry(address.to_ascii_lowercase()).or_default();
        let changed = notes.machine != machine;
        notes.machine = machine;
        changed
    }

    pub fn streamed(&mut self, address: &str, format: Format) {
        self.hosts
            .entry(address.to_ascii_lowercase())
            .or_default()
            .stream = Some(format);
    }

    /// Keeps what is remembered of the device at `from` under the address it moved to.
    pub fn moved(&mut self, from: &str, to: &str) {
        let (from, to) = (from.to_ascii_lowercase(), to.to_ascii_lowercase());
        if let Some(used) = self.last_used.remove(&from) {
            self.last_used.insert(to.clone(), used);
        }
        if let Some(notes) = self.hosts.remove(&from) {
            self.hosts.insert(to, notes);
        }
    }

    pub fn forget(&mut self, address: &str) {
        let address = address.to_ascii_lowercase();
        self.last_used.remove(&address);
        self.hosts.remove(&address);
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
        let text = serde_json::to_string_pretty(remembered)
            .context("could not encode what the launcher remembers")?;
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
    fn last_use_and_notes_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        assert_eq!(store.load().unwrap(), Remembered::default());
        let mut remembered = Remembered::default();
        let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_765_000_000);
        remembered.used("iMac.local", when - Duration::from_secs(60));
        remembered.used("Studio.local", when);
        let format = Format {
            video: VideoFormat::HevcMain444_10,
            width: 2560,
            height: 1440,
            fps: 60,
        };
        remembered.streamed("Studio.local", format);
        assert!(remembered.saw_machine("studio.local", Some(Machine::Compact)));
        assert!(!remembered.saw_machine("studio.local", Some(Machine::Compact)));
        store.save(&remembered).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.last_used("studio.local"), Some(when));
        assert_eq!(loaded.last_address(), Some("studio.local"));
        assert_eq!(
            loaded.notes("STUDIO.local"),
            Notes {
                machine: Some(Machine::Compact),
                stream: Some(format),
            }
        );
    }

    #[test]
    fn a_file_from_before_host_notes_and_the_settings_file_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("launcher.json"),
            r#"{ "show_stats": true, "last_used": { "studio.local": 1765000000 } }"#,
        )
        .unwrap();
        let loaded = Store::new(dir.path()).load().unwrap();
        assert!(loaded.last_used("studio.local").is_some());
        assert_eq!(loaded.notes("studio.local"), Notes::default());
    }

    #[test]
    fn a_stream_kept_in_an_older_shape_is_dropped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("launcher.json"),
            r#"{ "hosts": { "studio.local": { "machine": "Compact",
                "stream": { "codec": "Hevc", "width": 2560, "height": 1440, "fps": 60 } } } }"#,
        )
        .unwrap();
        let loaded = Store::new(dir.path()).load().unwrap();
        assert_eq!(
            loaded.notes("studio.local"),
            Notes {
                machine: Some(Machine::Compact),
                stream: None,
            }
        );
    }

    #[test]
    fn forgetting_a_device_forgets_its_notes() {
        let mut remembered = Remembered::default();
        remembered.saw_machine("studio.local", Some(Machine::Tower));
        remembered.forget("Studio.local");
        assert_eq!(remembered.notes("studio.local"), Notes::default());
    }

    #[test]
    fn an_unreadable_file_is_an_error_not_silent_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("launcher.json"), "{ not json").unwrap();
        let error = Store::new(dir.path()).load().unwrap_err();
        assert!(format!("{error:#}").contains("launcher.json"), "{error:#}");
    }
}
