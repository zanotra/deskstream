//! This client's identity, the hosts it paired with and its settings, in the per-user app data
//! directory.

use std::path::PathBuf;

use anyhow::{Context, Result};
use macstream_net::identity::Identity;
use macstream_net::store::{self, KnownHosts};
use serde::{Deserialize, Serialize};

use crate::decoding::Decoding;
use crate::periods::Periods;

#[derive(Clone)]
pub struct Data {
    dir: PathBuf,
}

impl Data {
    /// `%APPDATA%\zanotra\macstream\data` on Windows and
    /// `~/Library/Application Support/com.zanotra.macstream/client` on a Mac, unless `dir`
    /// overrides it.
    pub fn open(dir: Option<PathBuf>) -> Result<Self> {
        let dir = match dir {
            Some(dir) => dir,
            None => {
                let dirs = directories::ProjectDirs::from("com", "zanotra", "macstream")
                    .context("could not find the per-user app data directory")?;
                // The Mac host keeps its own identity in the directory itself.
                if cfg!(target_os = "macos") {
                    dirs.data_dir().join("client")
                } else {
                    dirs.data_dir().to_owned()
                }
            }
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

    /// What the GPU decoded when last measured.
    pub fn decoding(&self) -> Result<Decoding> {
        Ok(store::load(&self.dir.join(DECODING_FILE))?)
    }

    pub fn set_decoding(&self, decoding: &Decoding) -> Result<()> {
        Ok(store::save(&self.dir.join(DECODING_FILE), decoding)?)
    }

    /// Which sound devices kept their rate at their shortest period, as last probed.
    pub fn periods(&self) -> Result<Periods> {
        Ok(store::load(&self.dir.join(PERIODS_FILE))?)
    }

    pub fn set_periods(&self, periods: &Periods) -> Result<()> {
        Ok(store::save(&self.dir.join(PERIODS_FILE), periods)?)
    }
}

const AUDIO_FILE: &str = "audio.json";
const DECODING_FILE: &str = "decoding.json";
const PERIODS_FILE: &str = "periods.json";

/// What sessions do with sound. A session reads it as it starts; muting during a session changes
/// only that session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    /// Play the host's sound.
    pub sound: bool,
    /// Send this computer's microphone to the host. Off until the user turns it on, since it sends what
    /// the room says.
    pub microphone: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            sound: true,
            microphone: false,
        }
    }
}

/// The name a host shows for this client: the computer's name.
pub fn client_name() -> String {
    #[cfg(target_os = "macos")]
    if let Some(name) = crate::mac::computer_name() {
        return name;
    }
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "macstream client".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_settings_default_to_sound_without_the_microphone_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let data = Data::open(Some(dir.path().join("data"))).unwrap();
        assert_eq!(data.audio().unwrap(), AudioSettings::default());
        assert!(data.audio().unwrap().sound && !data.audio().unwrap().microphone);
        let changed = AudioSettings {
            sound: false,
            microphone: true,
        };
        data.set_audio(&changed).unwrap();
        let reopened = Data::open(Some(dir.path().join("data"))).unwrap();
        assert_eq!(reopened.audio().unwrap(), changed);
        // A file from before the microphone keeps its sound and leaves the microphone off.
        std::fs::write(
            dir.path().join("data").join(AUDIO_FILE),
            r#"{"sound":false}"#,
        )
        .unwrap();
        assert_eq!(
            reopened.audio().unwrap(),
            AudioSettings {
                sound: false,
                microphone: false
            }
        );
        std::fs::write(dir.path().join("data").join(AUDIO_FILE), "{ not json").unwrap();
        assert!(
            reopened.audio().is_err(),
            "a damaged file is an error, not silent defaults"
        );
    }

    #[test]
    fn decoding_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let data = Data::open(Some(dir.path().join("data"))).unwrap();
        assert_eq!(data.decoding().unwrap(), Decoding::default());
        let decoding = Decoding {
            gpu: "10de:2684 driver 1".into(),
            screen: (2560, 1440),
            formats: vec![(macstream_proto::control::VideoFormat::HevcMain, Some(6_000))],
        };
        data.set_decoding(&decoding).unwrap();
        let reopened = Data::open(Some(dir.path().join("data"))).unwrap();
        assert_eq!(reopened.decoding().unwrap(), decoding);
    }

    #[test]
    fn periods_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let data = Data::open(Some(dir.path().join("data"))).unwrap();
        assert_eq!(data.periods().unwrap(), Periods::default());
        let mut periods = Periods::default();
        periods.record("sonar", false, std::time::SystemTime::now());
        data.set_periods(&periods).unwrap();
        let reopened = Data::open(Some(dir.path().join("data"))).unwrap();
        assert_eq!(reopened.periods().unwrap(), periods);
    }
}
