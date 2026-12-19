//! In-process host lifecycle controller for the desktop app: starts, restarts and stops
//! `RunningHost` as settings change, watches live `HostStatus`, and exposes UI-ready state and
//! actions (pairing PIN, disconnect, per-client clipboard and unpair).

use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use deskstream_client::settings::Settings;
use deskstream_host::engine::{
    self, HostConfig, RunningHost, display_address, lan_address, load_paired_clients,
    permissions_missing, set_sharing_offline, unpair_offline,
};
use deskstream_launcher::host_ui::{HostViewState, format_pin, paired_client_rows};
use deskstream_launcher::ui::PairedClientRow;
use deskstream_net::PAIRING_WINDOW;
use deskstream_net::store::PairedClient;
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
#[derive(Default)]
pub struct HostController {
    running: Option<RunningHost>,
    applied: Option<AppliedConfig>,
    status_task: Option<JoinHandle<()>>,
    pin_expires: Option<Instant>,
    error: Option<String>,
    paired: Vec<PairedClient>,
}

impl HostController {
    /// Brings the live host in line with `settings.host`: starts it, stops it, restarts it when
    /// name/port/bitrate changed, or applies live macOS display-keeping changes.
    pub fn sync(
        &mut self,
        data_dir: Option<&Path>,
        settings: &Settings,
        runtime: &Handle,
        notify: impl Fn() + Send + 'static,
    ) {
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
        };
        match RunningHost::start(data_dir, config, runtime.clone()) {
            Ok(running) => {
                let mut status_rx = running.host().status();
                let task = runtime.spawn(async move {
                    while status_rx.changed().await.is_ok() {
                        notify();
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

    pub fn stop(&mut self) {
        if let Some(task) = self.status_task.take() {
            task.abort();
        }
        self.running = None;
        self.applied = None;
        self.pin_expires = None;
    }

    pub fn open_pairing(&mut self) -> bool {
        let Some(running) = &self.running else {
            return false;
        };
        let _pin = running.host().open_pairing();
        self.pin_expires = Some(Instant::now() + PAIRING_WINDOW);
        true
    }

    pub fn cancel_pairing(&mut self) {
        if let Some(running) = &self.running {
            running.host().close_pairing();
        }
        self.pin_expires = None;
    }

    pub fn disconnect(&self) {
        if let Some(running) = &self.running {
            running.host().disconnect();
        }
    }

    pub fn set_clipboard(
        &mut self,
        data_dir: Option<&Path>,
        index: usize,
        share: bool,
    ) -> Result<()> {
        let Some(client) = self.paired.get(index) else {
            return Ok(());
        };
        let sharing = Sharing { clipboard: share };
        if let Some(running) = &self.running {
            running.host().set_sharing(client.fingerprint, sharing)?;
        } else {
            set_sharing_offline(data_dir, client.fingerprint, sharing)?;
        }
        Ok(())
    }

    pub fn unpair(&mut self, data_dir: Option<&Path>, index: usize) -> Result<()> {
        let Some(client) = self.paired.get(index) else {
            return Ok(());
        };
        if let Some(running) = &self.running {
            running.host().unpair(client.fingerprint)?;
        } else {
            unpair_offline(data_dir, client.fingerprint)?;
        }
        Ok(())
    }

    pub fn address(&self, settings: &Settings) -> String {
        let port = self
            .running
            .as_ref()
            .map_or(settings.host.port, RunningHost::port);
        let ip = lan_address();
        display_address(ip.as_deref(), port)
    }

    pub fn default_name(&self) -> String {
        engine::default_host_name()
    }

    pub fn has_active_pin(&self) -> bool {
        self.pin_expires.is_some()
    }

    /// Reads the live host state and paired clients into UI view-model values.
    pub fn snapshot(
        &mut self,
        data_dir: Option<&Path>,
        settings: &Settings,
    ) -> (HostViewState, Vec<PairedClientRow>) {
        let (running, session_client, active_fp, pairing_pin, clients) =
            if let Some(running) = &self.running {
                let status = running.host().status().borrow().clone();
                let clients = running.host().paired_clients();
                let (name, fp) = match status.session {
                    Some(client) => (Some(client.name), Some(client.fingerprint)),
                    None => (None, None),
                };
                (true, name, fp, status.pairing_pin, clients)
            } else {
                let clients = load_paired_clients(data_dir).unwrap_or_default();
                (false, None, None, None, clients)
            };

        let pairing_pin = pairing_pin.map(|pin| format_pin(&pin));
        let pairing_remaining_secs = match (&pairing_pin, self.pin_expires) {
            (Some(_), Some(expires)) => {
                Some(expires.saturating_duration_since(Instant::now()).as_secs())
            }
            (Some(_), None) => {
                // Pairing opened via CLI control socket; start tracking its window here too.
                self.pin_expires = Some(Instant::now() + PAIRING_WINDOW);
                Some(PAIRING_WINDOW.as_secs())
            }
            (None, _) => {
                self.pin_expires = None;
                None
            }
        };

        let rows = paired_client_rows(&clients, active_fp);
        self.paired = clients;

        let state = HostViewState {
            enabled: settings.host.enabled,
            running,
            address: self.address(settings),
            session_client,
            pairing_pin,
            pairing_remaining_secs,
            permissions_missing: settings.host.enabled && permissions_missing(),
            error: self.error.clone(),
        };
        (state, rows)
    }
}

impl Drop for HostController {
    fn drop(&mut self) {
        self.stop();
    }
}
