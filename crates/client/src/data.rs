//! This client's identity and the hosts it paired with, in the per-user app data directory.

use std::path::PathBuf;

use anyhow::{Context, Result};
use macstream_net::identity::Identity;
use macstream_net::store::KnownHosts;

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
}

/// The name a host shows for this client: the computer's name.
pub fn client_name() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "macstream client".to_owned())
}
