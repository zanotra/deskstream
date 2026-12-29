//! Looking for a newer release, downloading it and restarting into it, as the update popup shows.

use anyhow::Result;
use deskstream_net::identity::Fingerprint;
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
    /// Downloaded and checked, held back by a session.
    Ready(Version),
    Installing(Version),
    /// In this copy's place, ending the sessions that hold the restart back.
    Ending(Version),
    Restarting(Version),
    /// In this copy's place, held back by a session or after restarting into it failed.
    Installed(Version),
    Failed {
        version: Option<Version>,
        error: String,
    },
}

/// How putting the downloaded copy in this one's place went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Install {
    Done,
    /// Nothing changed: the Windows service runs this copy and hosts a session, which restarting
    /// the service would end.
    ServiceSession,
}

/// The sessions restarting would end, by the device at the other end.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Sessions {
    outgoing: Option<Fingerprint>,
    hosted: Option<Fingerprint>,
    /// One the Windows service hosts.
    service: bool,
}

impl Sessions {
    fn any(&self) -> bool {
        *self != Self::default()
    }

    /// Whether each of these is among the `allowed`.
    fn within(&self, allowed: &Self) -> bool {
        (self.outgoing.is_none() || self.outgoing == allowed.outgoing)
            && (self.hosted.is_none() || self.hosted == allowed.hosted)
            && (!self.service || allowed.service)
    }
}

impl Update {
    /// The newer release this is about.
    pub fn release(&self) -> Option<&Version> {
        match self {
            Self::Available(version)
            | Self::Downloading { version, .. }
            | Self::Ready(version)
            | Self::Installing(version)
            | Self::Ending(version)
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
                | Self::Ending(_)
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
        // Pressed while a session runs, the button said it ends the session. One that starts after
        // the press holds the update back until the next press.
        self.update_ends = self.sessions();
        match self.update.clone() {
            Update::Available(version)
            | Update::Failed {
                version: Some(version),
                ..
            } => {
                self.updater.download(&version);
                self.update = Update::Downloading {
                    version,
                    done: 0,
                    total: None,
                };
            }
            Update::Ready(version) => {
                self.install(version);
            }
            Update::Installed(version) => {
                self.restart(version);
            }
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
        if self.sessions().within(&self.update_ends) {
            self.service_session = false;
            self.updater.install(self.update_ends.service);
            self.update = Update::Installing(version);
        }
    }

    pub fn installed(&mut self, result: Result<Install>) {
        let Update::Installing(version) = self.update.clone() else {
            return;
        };
        match result {
            Ok(Install::Done) => self.restart(version),
            Ok(Install::ServiceSession) => {
                self.service_session = true;
                self.update = Update::Ready(version);
            }
            Err(error) => self.update_failed(version, error),
        }
    }

    /// Restarts into the installed copy, once the sessions it may end have ended.
    fn restart(&mut self, version: Version) {
        let sessions = self.sessions();
        if sessions.any() {
            if sessions.within(&self.update_ends) {
                self.update = Update::Ending(version);
                self.disconnect_session();
                self.host.disconnect();
            } else {
                self.update = Update::Installed(version);
            }
            return;
        }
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

    /// The next session, even with the same device, is another one the update must ask about.
    pub(super) fn outgoing_ended(&mut self) {
        self.update_ends.outgoing = None;
        self.sessions_changed();
    }

    /// A session may have ended, or a client connected again while the update waited for it to.
    pub(super) fn sessions_changed(&mut self) {
        if let Update::Ending(version) = self.update.clone() {
            self.restart(version);
        }
    }

    fn update_failed(&mut self, version: Version, error: anyhow::Error) {
        tracing::warn!("could not update to {version}: {error:#}");
        self.update = Update::Failed {
            version: Some(version),
            error: rows::capitalized(&format!("{error:#}")),
        };
    }

    fn sessions(&self) -> Sessions {
        Sessions {
            outgoing: self.session.as_ref().map(|s| s.peer.fingerprint),
            hosted: self.snapshot.active,
            service: self.service_session,
        }
    }

    /// The page with the notes of the release the popup offers.
    pub fn release_notes(&self) -> Option<String> {
        self.update.release().map(deskstream_update::notes_url)
    }

    pub fn update_view(&self) -> UpdateView {
        view(&self.update, self.sessions().any())
    }
}

/// What the popup shows for `update`, `in_session` while one runs that updating would end.
pub fn view(update: &Update, in_session: bool) -> UpdateView {
    let current = env!("CARGO_PKG_VERSION");
    let restarts = "DeskStream restarts to finish, which ends the session.";
    let button = |label: &str| match in_session {
        true => "End and update".to_owned(),
        false => label.to_owned(),
    };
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
            view.detail = if in_session {
                format!("You have {current}. {restarts}")
            } else {
                format!("You have {current}. DeskStream restarts to finish.")
            };
            view.action = button("Update");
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
            view.detail = if in_session {
                restarts.into()
            } else {
                "Restart DeskStream to finish.".into()
            };
            view.action = button("Restart");
        }
        Update::Installing(version) | Update::Ending(version) | Update::Restarting(version) => {
            view.stage = UpdateStage::Installing;
            view.title = format!("Installing DeskStream {version}");
            view.detail = "DeskStream restarts in a moment.".into();
        }
        Update::Installed(version) => {
            view.stage = UpdateStage::Installed;
            view.title = format!("DeskStream {version} is installed");
            view.detail = if in_session {
                restarts.into()
            } else {
                "Restart DeskStream to use it.".into()
            };
            view.action = button("Restart");
        }
        Update::Failed { version, error } => {
            view.stage = UpdateStage::Failed;
            view.title = match version {
                Some(version) => format!("Could not update to {version}"),
                None => "Could not check for updates".into(),
            };
            view.detail = error.clone();
            if version.is_some() && in_session {
                view.detail.push_str(" Updating ends the session.");
            }
            view.action = match version {
                Some(_) => button("Try again"),
                None => "Try again".into(),
            };
        }
    }
    view
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.)
}
