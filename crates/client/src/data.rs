//! This client's identity, the hosts it paired with and its settings, in the per-user app data
//! directory.

use std::path::PathBuf;

use anyhow::{Context, Result};
use macstream_net::identity::Identity;
use macstream_net::store::{self, KnownHosts};
use serde::{Deserialize, Serialize};

#[derive(Clone)]
pub struct Data {
    dir: PathBuf,
}

impl Data {
    /// `%APPDATA%\zanotra\macstream\data` on Windows, unless `dir` overrides it.
    pub fn open(dir: Option<PathBuf>) -> Result<Self> {
        let dir = match dir {
            Some(dir) => dir,
            None => directories::ProjectDirs::from("com", "zanotra", "macstream")
                .context("could not find the per-user app data directory")?
                .data_dir()
                .to_owned(),
        };
        Ok(Self { dir })
    }

    /// Where everything is kept, for other files that belong beside it.
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn identity(&self) -> Result<Identity> {
        Ok(Identity::load_or_create(&self.dir)?)
    }

    pub fn known_hosts(&self) -> Result<KnownHosts> {
        Ok(KnownHosts::load(self.dir.join("known_hosts.json"))?)
    }

    /// What sessions do with sound, as last saved.
    pub fn audio(&self) -> Result<AudioSettings> {
        Ok(store::load(&self.dir.join(AUDIO_FILE))?)
    }

    pub fn set_audio(&self, settings: &AudioSettings) -> Result<()> {
        Ok(store::save(&self.dir.join(AUDIO_FILE), settings)?)
    }
}

const AUDIO_FILE: &str = "audio.json";

/// What sessions do with sound. A session reads it as it starts; muting during a session changes
/// only that session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    /// Play the Mac's sound.
    pub sound: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self { sound: true }
    }
}

/// The name a host shows for this client: the computer's name.
pub fn client_name() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "macstream client".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_settings_default_to_sound_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let data = Data::open(Some(dir.path().join("data"))).unwrap();
        assert!(data.audio().unwrap().sound);
        data.set_audio(&AudioSettings { sound: false }).unwrap();
        let reopened = Data::open(Some(dir.path().join("data"))).unwrap();
        assert!(!reopened.audio().unwrap().sound);
        std::fs::write(dir.path().join("data").join(AUDIO_FILE), "{ not json").unwrap();
        assert!(
            reopened.audio().is_err(),
            "a damaged file is an error, not silent defaults"
        );
    }
}
