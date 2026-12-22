//! Looking for a newer release, downloading it and restarting into it, as the update popup shows.

use anyhow::Result;
use deskstream_update::Version;

use super::{Connections, HostControl, Launcher, System, Updater};
use crate::rows;
use crate::ui::{UpdateStage, UpdateView};

/// Where updating stands.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Update {
    /// Nothing asked yet, or only automatic checks that found nothing to show.
    #[default]
    Unknown,
    /// Asked for from the window, so the popup waits for the answer.
    Checking,
    Latest,
    Available(Version),
    Downloading {
        version: Version,
        done: u64,
        total: Option<u64>,
    },
    /// Downloaded and checked, waiting for sessions to end before restarting.
    Ready(Version),
    Installing(Version),
    Restarting(Version),
    /// In this copy's place, waiting for sessions to end or after restarting into it failed.
    Installed(Version),
    Failed {
        version: Option<Version>,
        error: String,
    },
}

impl Update {
    /// The newer release this is about.
    pub fn release(&self) -> Option<&Version> {
        match self {
            Self::Available(version)
            | Self::Downloading { version, .. }
            | Self::Ready(version)
            | Self::Installing(version)
            | Self::Restarting(version)
            | Self::Installed(version)
            | Self::Failed {
                version: Some(version),
                ..
            } => Some(version),
            _ => None,
        }
    }

    /// Whether a release is on its way in, which a later check must not disturb.
    fn underway(&self) -> bool {
        matches!(
            self,
            Self::Downloading { .. }
                | Self::Ready(_)
                | Self::Installing(_)
                | Self::Restarting(_)
                | Self::Installed(_)
        )
    }
}

impl<H: HostControl, C: Connections, O: System, U: Updater> Launcher<H, C, O, U> {
    /// Looks for a newer release: `manual` from the window, which shows the answer, else on the
    /// daily schedule, which shows only a newer release.
    pub fn check_for_updates(&mut self, manual: bool) {
        if self.update.underway() {
            return;
        }
        if manual {
            self.update = Update::Checking;
        } else if !self.settings.general.check_for_updates {
            return;
        }
        if !self.checking {
            self.checking = true;
            self.updater.check();
        }
    }

    pub fn checked(&mut self, newer: Result<Option<Version>>) {
        self.checking = false;
        if self.update.underway() {
            return;
        }
        let manual = self.update == Update::Checking;
        match newer {
            Ok(Some(version)) => self.update = Update::Available(version),
            Ok(None) => self.update = Update::Latest,
            Err(error) if manual => {
                tracing::warn!("could not check for updates: {error:#}");
                self.update = Update::Failed {
                    version: None,
                    error: rows::capitalized(&format!("{error:#}")),
                };
            }
            Err(error) => tracing::info!("could not check for updates: {error:#}"),
        }
    }

    /// The popup's button: download what is available, install or restart into what is ready, or
    /// try again.
    pub fn update_now(&mut self) {
        match self.update.clone() {
            Update::Available(version)
            | Update::Failed {
                version: Some(version),
                ..
            } => {
                if !self.blocked() {
                    self.updater.download(&version);
                    self.update = Update::Downloading {
                        version,
                        done: 0,
                        total: None,
                    };
                }
            }
            Update::Ready(version) => self.install(version),
            Update::Installed(version) if !self.blocked() => self.restart(version),
            Update::Failed { version: None, .. } => self.check_for_updates(true),
            _ => {}
        }
    }

    pub fn downloading(&mut self, done: u64, total: Option<u64>) {
        if let Update::Downloading { version, .. } = &self.update {
            let version = version.clone();
            self.update = Update::Downloading {
                version,
                done,
                total,
            };
        }
    }

    pub fn downloaded(&mut self, result: Result<()>) {
        let Update::Downloading { version, .. } = self.update.clone() else {
            return;
        };
        match result {
            Ok(()) => {
                self.update = Update::Ready(version.clone());
                self.install(version);
            }
            Err(error) => self.update_failed(version, error),
        }
    }

    fn install(&mut self, version: Version) {
        // A session started while downloading waits for its end; the popup says so.
        if !self.blocked() {
            self.updater.install();
            self.update = Update::Installing(version);
        }
    }

    pub fn installed(&mut self, result: Result<()>) {
        let Update::Installing(version) = self.update.clone() else {
            return;
        };
        match result {
            // A session started during the install holds the restart back; the popup says so.
            Ok(()) if self.blocked() => self.update = Update::Installed(version),
            Ok(()) => self.restart(version),
            Err(error) => self.update_failed(version, error),
        }
    }

    fn restart(&mut self, version: Version) {
        match self.updater.relaunch() {
            Ok(()) => {
                self.update = Update::Restarting(version);
                self.updates.quit = true;
            }
            // The new copy is in this one's place, so it runs at the next start.
            Err(error) => {
                tracing::warn!("could not restart: {error:#}");
                self.update = Update::Installed(version);
            }
        }
    }

    fn update_failed(&mut self, version: Version, error: anyhow::Error) {
        tracing::warn!("could not update to {version}: {error:#}");
        self.update = Update::Failed {
            version: Some(version),
            error: rows::capitalized(&format!("{error:#}")),
        };
    }

    /// Restarting ends sessions in both directions.
    fn blocked(&self) -> bool {
        self.busy() || self.snapshot.active.is_some()
    }

    /// The page with the notes of the release the popup offers.
    pub fn release_notes(&self) -> Option<String> {
        self.update.release().map(deskstream_update::notes_url)
    }

    pub fn update_view(&self) -> UpdateView {
        view(&self.update, self.blocked())
    }
}

/// What the popup shows for `update`, `blocked` while a session holds restarting back.
pub fn view(update: &Update, blocked: bool) -> UpdateView {
    let current = env!("CARGO_PKG_VERSION");
    let wait = "Updating restarts DeskStream. End the session first.";
    let mut view = UpdateView {
        badge: update.release().is_some(),
        ..Default::default()
    };
    match update {
        Update::Unknown | Update::Checking => {
            view.stage = UpdateStage::Checking;
            view.title = "Checking for updates…".into();
        }
        Update::Latest => {
            view.stage = UpdateStage::Latest;
            view.title = "DeskStream is up to date".into();
            view.detail = format!("You have the latest version, {current}.");
        }
        Update::Available(version) => {
            view.stage = UpdateStage::Available;
            view.title = format!("DeskStream {version} is available");
            view.detail = if blocked {
                wait.into()
            } else {
                format!("You have {current}. DeskStream restarts to finish.")
            };
            view.action = "Update".into();
            view.can_act = !blocked;
        }
        Update::Downloading {
            version,
            done,
            total,
        } => {
            view.stage = UpdateStage::Downloading;
            view.title = format!("Downloading DeskStream {version}");
            view.progress = total
                .filter(|&total| total > 0)
                .map(|total| (*done as f64 / total as f64).clamp(0., 1.) as f32);
            view.detail = match total {
                Some(total) => format!("{} of {}", megabytes(*done), megabytes(*total)),
                None => megabytes(*done),
            };
        }
        Update::Ready(version) => {
            view.stage = UpdateStage::Ready;
            view.title = format!("DeskStream {version} is ready");
            view.detail = if blocked {
                wait.into()
            } else {
                "Restart DeskStream to finish.".into()
            };
            view.action = "Restart".into();
            view.can_act = !blocked;
        }
        Update::Installing(version) | Update::Restarting(version) => {
            view.stage = UpdateStage::Installing;
            view.title = format!("Installing DeskStream {version}");
            view.detail = "DeskStream restarts in a moment.".into();
        }
        Update::Installed(version) => {
            view.stage = UpdateStage::Installed;
            view.title = format!("DeskStream {version} is installed");
            view.detail = if blocked {
                wait.into()
            } else {
                "Restart DeskStream to use it.".into()
            };
            view.action = "Restart".into();
            view.can_act = !blocked;
        }
        Update::Failed { version, error } => {
            view.stage = UpdateStage::Failed;
            view.title = match version {
                Some(version) => format!("Could not update to {version}"),
                None => "Could not check for updates".into(),
            };
            view.detail = error.clone();
            view.action = "Try again".into();
            view.can_act = version.is_none() || !blocked;
        }
    }
    view
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.)
}
