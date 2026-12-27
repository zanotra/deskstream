//! In-process host lifecycle controller for the desktop app: starts, restarts and stops
//! `RunningHost` as settings change, watches live `HostStatus`, and exposes UI-ready state and
//! actions (pairing PIN, disconnect, per-client clipboard and unpair).

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use deskstream_client::settings::Settings;
use deskstream_host::engine::{
    HostConfig, RunningHost, add_paired_offline, display_address, lan_address, load_paired_clients,
    set_sharing_offline, unpair_offline,
};
use deskstream_launcher::core::{HostControl, HostSnapshot};
use deskstream_launcher::host_ui::{HostViewState, format_pin, no_encoder};
use deskstream_net::PairedPeer;
use deskstream_net::identity::Fingerprint;
use deskstream_net::store::KnownHost;
use deskstream_proto::share::Sharing;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

#[derive(Clone, Debug, PartialEq, Eq)]
struct AppliedConfig {
    name: Option<String>,
    port: u16,
    bitrate_mbps: Option<u32>,
}

impl AppliedConfig {
    fn from_settings(settings: &Settings) -> Self {
        Self {
            name: settings.host.name.clone(),
            port: settings.host.port,
            bitrate_mbps: settings.host.bitrate_mbps,
        }
    }
}

/// Manages the optional in-process host for the desktop app.
/// Must be declared before the Tokio `Runtime` in `App` so its `Drop` runs while the runtime is
/// still live.
pub struct HostController {
    data_dir: Option<PathBuf>,
    runtime: Handle,
    notify: Arc<dyn Fn(Option<PairedPeer>) + Send + Sync>,
    running: Option<RunningHost>,
    applied: Option<AppliedConfig>,
    status_task: Option<JoinHandle<()>>,
    error: Option<String>,
}

impl HostController {
    pub fn new(
        data_dir: Option<PathBuf>,
        runtime: Handle,
        notify: impl Fn(Option<PairedPeer>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            data_dir,
            runtime,
            notify: Arc::new(notify),
            running: None,
            applied: None,
            status_task: None,
            error: None,
        }
    }

    fn stop(&mut self) {
        if let Some(task) = self.status_task.take() {
            task.abort();
        }
        self.running = None;
        self.applied = None;
    }
}

impl HostControl for HostController {
    fn sync(&mut self, settings: &Settings) {
        if !settings.host.enabled {
            self.stop();
            self.error = None;
            return;
        }
        let wanted = AppliedConfig::from_settings(settings);
        if self.running.is_some() && self.applied.as_ref() == Some(&wanted) {
            #[cfg(target_os = "macos")]
            if let Some(running) = &self.running
                && let Err(error) = running.set_keep_made_displays(settings.host.keep_made_displays)
            {
                tracing::warn!("could not update keep_made_displays: {error}");
            }
            return;
        }
        // Drop any previous instance first so its UDP port and control socket are freed before
        // binding the replacement.
        self.stop();
        self.error = None;
        let config = HostConfig {
            name: settings.host.name.clone(),
            port: settings.host.port,
            bitrate_mbps: settings.host.bitrate_mbps,
            keep_made_displays: Some(settings.host.keep_made_displays),
            #[cfg(windows)]
            service_worker: None,
        };
        match RunningHost::start_with_runtime(
            self.data_dir.as_deref(),
            config,
            self.runtime.clone(),
        ) {
            Ok(running) => {
                let mut status_rx = running.host().status();
                let notify = self.notify.clone();
                let task = self.runtime.spawn(async move {
                    // Sequences belong to this host instance. Hand each event to the core,
                    // which owns retries even if settings restart the host.
                    let mut delivered = 0;
                    loop {
                        let paired = status_rx
                            .borrow_and_update()
                            .last_paired
                            .clone()
                            .filter(|event| event.sequence > delivered)
                            .map(|event| {
                                delivered = event.sequence;
                                event.peer
                            });
                        notify(paired);
                        if status_rx.changed().await.is_err() {
                            break;
                        }
                    }
                });
                self.running = Some(running);
                self.applied = Some(wanted);
                self.status_task = Some(task);
            }
            Err(error) => {
                tracing::warn!("could not start in-app host: {error:#}");
                self.error = Some(format!("{error:#}"));
            }
        }
    }

    fn open_pairing(&self) -> bool {
        let Some(running) = &self.running else {
            return false;
        };
        running.host().open_pairing();
        true
    }

    fn cancel_pairing(&self) {
        if let Some(running) = &self.running {
            running.host().close_pairing();
        }
    }

    fn disconnect(&self) {
        if let Some(running) = &self.running {
            running.host().disconnect();
        }
    }

    fn set_clipboard(&self, fingerprint: Fingerprint, share: bool) -> Result<()> {
        let sharing = Sharing { clipboard: share };
        let paired = if let Some(running) = &self.running {
            running.host().set_sharing(fingerprint, sharing)?
        } else {
            set_sharing_offline(self.data_dir.as_deref(), fingerprint, sharing)?
        };
        anyhow::ensure!(paired, "device {} is no longer paired", fingerprint.short());
        Ok(())
    }

    fn add_paired(&self, peer: &KnownHost) -> Result<()> {
        if let Some(running) = &self.running {
            running
                .host()
                .add_paired(peer.name.clone(), peer.fingerprint)?;
            Ok(())
        } else {
            add_paired_offline(
                self.data_dir.as_deref(),
                peer.name.clone(),
                peer.fingerprint,
            )
        }
    }

    fn unpair(&self, fingerprint: Fingerprint) -> Result<()> {
        if let Some(running) = &self.running {
            running.host().unpair(fingerprint)?;
        } else {
            unpair_offline(self.data_dir.as_deref(), fingerprint)?;
        }
        Ok(())
    }

    fn snapshot(&self, settings: &Settings) -> HostSnapshot {
        let (status, clients, port) = if let Some(running) = &self.running {
            // On its own, so the status is let go before the clients are locked.
            let status = running.host().status().borrow().clone();
            (status, Ok(running.host().paired_clients()), running.port())
        } else {
            (
                Default::default(),
                load_paired_clients(self.data_dir.as_deref()),
                settings.host.port,
            )
        };
        HostSnapshot {
            clients,
            addresses: status.addresses,
            active: status.session.as_ref().map(|client| client.fingerprint),
            state: HostViewState {
                enabled: settings.host.enabled,
                running: self.running.is_some(),
                address: display_address(lan_address().as_deref(), port),
                session_client: status.session.map(|client| client.name),
                pairing_pin: status.pairing_pin.as_ref().map(format_pin),
                error: self.error.clone().or_else(|| {
                    self.running
                        .as_ref()
                        .is_some_and(|running| running.host().formats().is_empty())
                        .then(|| no_encoder(cfg!(windows)))
                }),
                ..Default::default()
            },
        }
    }
}

impl Drop for HostController {
    fn drop(&mut self) {
        self.stop();
    }
}
