//! This client's identity, the hosts it paired with and its settings, in the per-user app data
//! directory.

use std::path::PathBuf;

use anyhow::{Context, Result};
use deskstream_net::Tokens;
use deskstream_net::identity::{Fingerprint, Identity};
use deskstream_net::store::{self, KnownHosts, PairedClients};

use crate::decoding::Decoding;
use crate::periods::Periods;
use crate::places::Left;
use crate::settings::{self, Settings};

#[derive(Clone)]
pub struct Data {
    dir: PathBuf,
    /// Shared TLS identity directory used by both client and host roles on this device.
    identity_dir: PathBuf,
    /// Directory where the host keeps `paired-clients.json` alongside this data directory.
    host_dir: PathBuf,
}

impl Data {
    /// `%APPDATA%\zanotra\deskstream\data` on Windows and
    /// `~/Library/Application Support/com.zanotra.deskstream/client` on a Mac, unless `dir`
    /// overrides it, which also leaves any folder from before the rename where it is.
    pub fn open(override_dir: Option<PathBuf>) -> Result<Self> {
        let identity_dir = store::identity_dir(override_dir.as_deref())?;
        let host_dir = store::host_data_dir(override_dir.as_deref())?;
        let dir = match override_dir {
            Some(dir) => dir,
            None => {
                let dirs = store::app_dirs()?;
                // Keep client settings and known hosts apart from the Mac host's own files,
                // while sharing the single device identity in `dirs.data_dir()`.
                if cfg!(target_os = "macos") {
                    dirs.data_dir().join("client")
                } else {
                    dirs.data_dir().to_owned()
                }
            }
        };
        Ok(Self {
            dir,
            identity_dir,
            host_dir,
        })
    }

    /// Where everything is kept, for other files that belong beside it.
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn identity(&self) -> Result<Identity> {
        Ok(Identity::load_or_create(&self.identity_dir)?)
    }

    /// What spares sessions with the hosts it connected to before a round trip.
    pub fn tokens(&self) -> Tokens {
        Tokens::new(self.dir.join(TOKENS_DIR))
    }

    pub fn paired_clients(&self) -> Result<PairedClients> {
        Ok(PairedClients::load(
            self.host_dir.join(store::PAIRED_CLIENTS_FILE),
        )?)
    }

    pub fn known_hosts(&self) -> Result<KnownHosts> {
        // The settings carry clipboard sharing over from this file, which drops it the next time
        // it is written, so they are made first.
        settings::create(&self.dir)?;
        Ok(KnownHosts::load(self.dir.join(settings::KNOWN_HOSTS_FILE))?)
    }

    /// What the person chose, carried over from the files before it on first use.
    pub fn settings(&self) -> Result<Settings> {
        settings::load(&self.dir)
    }

    pub fn set_settings(&self, settings: &Settings) -> Result<()> {
        settings::save(&self.dir, settings)
    }

    /// Keeps where the session menu's button was dragged to, as a fraction of the window.
    pub fn set_menu_button_at(&self, at: (f32, f32)) -> Result<()> {
        let mut settings = self.settings()?;
        settings.window.menu_button_at = Some(at);
        self.set_settings(&settings)
    }

    pub fn settings_path(&self) -> PathBuf {
        self.dir.join(settings::FILE)
    }

    /// What the GPU decoded when last measured.
    pub fn decoding(&self) -> Result<Decoding> {
        Ok(store::load(&self.dir.join(DECODING_FILE))?)
    }

    pub fn set_decoding(&self, decoding: &Decoding) -> Result<()> {
        Ok(store::save(&self.dir.join(DECODING_FILE), decoding)?)
    }

    /// Where the windows of sessions with `host` were left.
    pub fn places(&self, host: Fingerprint) -> Result<Left> {
        Ok(store::load(&self.places_path(host))?)
    }

    pub fn set_places(&self, host: Fingerprint, places: &Left) -> Result<()> {
        Ok(store::save(&self.places_path(host), places)?)
    }

    pub fn forget_places(&self, host: Fingerprint) -> Result<()> {
        let path = self.places_path(host);
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("could not remove {}", path.display()))
            }
            _ => Ok(()),
        }
    }

    /// Each host has a file of its own, since sessions with several run as separate processes.
    fn places_path(&self, host: Fingerprint) -> PathBuf {
        // Windows takes no colons in a file name.
        let name = host.to_string().replace(':', "");
        self.dir.join(PLACES_DIR).join(format!("{name}.json"))
    }

    /// Which sound devices kept their rate at their shortest period, as last probed.
    pub fn periods(&self) -> Result<Periods> {
        Ok(store::load(&self.dir.join(PERIODS_FILE))?)
    }

    pub fn set_periods(&self, periods: &Periods) -> Result<()> {
        Ok(store::save(&self.dir.join(PERIODS_FILE), periods)?)
    }
}

const TOKENS_DIR: &str = "tokens";
const PLACES_DIR: &str = "windows";
const DECODING_FILE: &str = "decoding.json";
const PERIODS_FILE: &str = "periods.json";

/// The name a host shows for this client: the computer's name.
pub fn client_name() -> String {
    #[cfg(target_os = "macos")]
    if let Some(name) = crate::mac::computer_name() {
        return name;
    }
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "DeskStream client".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Rect;
    use crate::places::{Fill, Place};

    #[test]
    fn clipboard_sharing_is_carried_over_before_the_paired_devices_are_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let data = Data::open(Some(dir.path().to_owned())).unwrap();
        let fingerprint = serde_json::to_string(&Fingerprint([1; 32])).unwrap();
        std::fs::write(
            dir.path().join(settings::KNOWN_HOSTS_FILE),
            format!(
                r#"[{{ "name": "Mac", "address": "mac.local", "fingerprint": {fingerprint}, "share_clipboard": false }}]"#
            ),
        )
        .unwrap();
        let mut hosts = data.known_hosts().unwrap();
        hosts.add(hosts.list()[0].clone()).unwrap();
        assert!(!data.settings().unwrap().sharing.clipboard);
    }

    #[test]
    fn decoding_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let data = Data::open(Some(dir.path().join("data"))).unwrap();
        assert_eq!(data.decoding().unwrap(), Decoding::default());
        let decoding = Decoding {
            gpu: "10de:2684 driver 1".into(),
            screen: (2560, 1440),
            formats: vec![(
                deskstream_proto::control::VideoFormat::HevcMain,
                Some(6_000),
            )],
        };
        data.set_decoding(&decoding).unwrap();
        let reopened = Data::open(Some(dir.path().join("data"))).unwrap();
        assert_eq!(reopened.decoding().unwrap(), decoding);
    }

    #[test]
    fn each_hosts_windows_are_remembered_until_it_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let data = Data::open(Some(dir.path().join("data"))).unwrap();
        let (studio, laptop) = (Fingerprint([1; 32]), Fingerprint([2; 32]));
        assert_eq!(data.places(studio).unwrap(), Left::default());
        let mut places = Left::default();
        places.insert(
            1,
            Place {
                monitor: r"\\?\DISPLAY#ABC1234#5&1".into(),
                fill: Fill::FullScreen,
                window: Rect {
                    left: 10,
                    top: 20,
                    width: 1280,
                    height: 720,
                },
            },
        );
        data.set_places(studio, &places).unwrap();
        let reopened = Data::open(Some(dir.path().join("data"))).unwrap();
        assert_eq!(reopened.places(studio).unwrap(), places);
        assert_eq!(reopened.places(laptop).unwrap(), Left::default());
        reopened.forget_places(studio).unwrap();
        assert_eq!(reopened.places(studio).unwrap(), Left::default());
        reopened.forget_places(studio).unwrap();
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

    #[test]
    fn client_and_host_share_identity_and_paired_clients_under_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let data = Data::open(Some(dir.path().to_owned())).unwrap();
        let client_id = data.identity().unwrap();
        let shared_id =
            Identity::load_or_create(&store::identity_dir(Some(dir.path())).unwrap()).unwrap();
        assert_eq!(client_id.fingerprint(), shared_id.fingerprint());

        let peer_fp = Fingerprint([9; 32]);
        data.paired_clients()
            .unwrap()
            .add("Studio Mac".into(), peer_fp)
            .unwrap();
        let host_clients = deskstream_net::store::PairedClients::load(
            store::host_data_dir(Some(dir.path()))
                .unwrap()
                .join(store::PAIRED_CLIENTS_FILE),
        )
        .unwrap();
        assert_eq!(host_clients.find(peer_fp).unwrap().name, "Studio Mac");
    }
}
