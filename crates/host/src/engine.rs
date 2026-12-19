//! Embeddable host engine for the desktop app: starts and stops hosting cleanly in-process,
//! keeps the local control channel answering while running, and exposes host status, paired
//! clients and LAN address helpers.

use std::net::{IpAddr, UdpSocket};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use deskstream_net::store::{PairedClient, PairedClients};

/// Worker count for the host's dedicated Tokio runtime: at least 2 so QUIC I/O, video sends,
/// control/input and background transfers never serialize on one thread, capped at 4 so high-core
/// machines do not spawn excess idle threads inside the desktop app.
pub fn host_worker_threads(parallelism: usize) -> usize {
    parallelism.clamp(2, 4)
}

/// Builds the dedicated multi-threaded Tokio runtime used by both in-app and CLI hosting, with
/// elevated OS scheduling priority on macOS (`QOS_CLASS_USER_INTERACTIVE`) and Windows
/// (`THREAD_PRIORITY_ABOVE_NORMAL`).
pub fn build_runtime() -> Result<tokio::runtime::Runtime> {
    let workers = host_worker_threads(
        std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(2),
    );
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(workers)
        .thread_name("deskstream-host")
        .enable_all();
    #[cfg(target_os = "macos")]
    builder.on_thread_start(crate::mac::raise_thread_qos);
    #[cfg(windows)]
    builder.on_thread_start(crate::win::raise_thread_priority);
    builder
        .build()
        .context("cannot start the host network runtime")
}

/// Configuration for an in-process host instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostConfig {
    /// Name shown to connecting devices. None uses the computer's OS name.
    pub name: Option<String>,
    /// UDP port to listen on.
    pub port: u16,
    /// Optional video bitrate cap in megabits per second. None chooses automatically.
    pub bitrate_mbps: Option<u32>,
    /// On macOS, whether virtual displays made for sessions stay after the session ends.
    pub keep_made_displays: Option<bool>,
}

/// The default name shown to connecting devices for this computer.
pub fn default_host_name() -> String {
    #[cfg(target_os = "macos")]
    {
        crate::mac::computer_name()
    }
    #[cfg(windows)]
    {
        crate::win::computer_name()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        ["HOSTNAME", "COMPUTERNAME"]
            .iter()
            .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
            .unwrap_or_else(|| "deskstream".to_owned())
    }
}

/// Best-effort local LAN IPv4 address for connecting from another machine on the same network.
/// Connects a UDP socket to a non-local target without transmitting any packet so the OS routing
/// table selects the outbound interface.
pub fn lan_address() -> Option<String> {
    for probe in ["10.255.255.255:80", "192.0.2.1:80"] {
        let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if socket.connect(probe).is_err() {
            continue;
        }
        let Ok(local) = socket.local_addr() else {
            continue;
        };
        if let IpAddr::V4(ip) = local.ip()
            && !ip.is_loopback()
            && !ip.is_unspecified()
        {
            return Some(ip.to_string());
        }
    }
    None
}

/// How the UI displays this computer's address to type on another device.
pub fn display_address(ip: Option<&str>, port: u16) -> String {
    match (ip, port == deskstream_proto::DEFAULT_PORT) {
        (Some(ip), true) => ip.to_owned(),
        (Some(ip), false) => format!("{ip}:{port}"),
        (None, _) => format!("Port {port}"),
    }
}

/// Live macOS privacy and optional audio status for the guided permissions checklist.
/// Never prompts the OS when queried.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MacPermissions {
    /// Screen & System Audio Recording (`CGPreflightScreenCaptureAccess`).
    pub screen_recording: bool,
    /// Accessibility (`AXIsProcessTrustedWithOptions(false)`).
    pub accessibility: bool,
    /// Optional BlackHole audio device for PC-to-Mac microphone passthrough.
    pub blackhole: bool,
}

impl MacPermissions {
    /// Whether every permission required for hosting on macOS is granted.
    pub fn all_required(self) -> bool {
        self.screen_recording && self.accessibility
    }
}

/// Queries live macOS hosting permissions without triggering any system prompt.
/// Returns all granted on non-macOS platforms.
pub fn mac_permissions() -> MacPermissions {
    #[cfg(target_os = "macos")]
    {
        MacPermissions {
            screen_recording: crate::mac::permissions::screen_recording_allowed(),
            accessibility: crate::mac::permissions::accessibility_allowed(false),
            blackhole: crate::mac::blackhole_available(),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        MacPermissions {
            screen_recording: true,
            accessibility: true,
            blackhole: true,
        }
    }
}

/// Whether macOS permissions required for hosting (Screen Recording and Accessibility) are
/// missing. Always false on other platforms.
pub fn permissions_missing() -> bool {
    !mac_permissions().all_required()
}

/// Requests Screen Recording access (so macOS adds deskstream to the System Settings list) and
/// opens Privacy & Security -> Screen & System Audio Recording.
pub fn open_screen_recording_settings() {
    #[cfg(target_os = "macos")]
    {
        crate::mac::permissions::request_screen_recording();
        open_macos_url(crate::mac::permissions::SCREEN_RECORDING_SETTINGS);
    }
}

/// Prompts Accessibility registration and opens Privacy & Security -> Accessibility.
pub fn open_accessibility_settings() {
    #[cfg(target_os = "macos")]
    {
        crate::mac::permissions::accessibility_allowed(true);
        open_macos_url(crate::mac::permissions::ACCESSIBILITY_SETTINGS);
    }
}

#[cfg(target_os = "macos")]
fn open_macos_url(url: &str) {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSString, NSURL};

    if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

/// Where the host keeps its paired clients and macOS display state.
pub fn host_data_dir(data_dir_override: Option<&Path>) -> Result<PathBuf> {
    Ok(deskstream_net::store::host_data_dir(data_dir_override)?)
}

/// Returns a clear conflict message if the `DeskstreamHost` Windows Service is already active
/// and owns hosting on this computer. Always `None` on non-Windows platforms.
pub fn service_conflict_message() -> Option<String> {
    #[cfg(windows)]
    {
        crate::win::service::query_state()
            .and_then(crate::windows_service::ServiceState::conflict_message)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Whether the host already has at least one paired client saved on disk.
pub fn has_existing_pairings(data_dir_override: Option<&Path>) -> bool {
    load_paired_clients(data_dir_override).is_ok_and(|clients| !clients.is_empty())
}

/// Reads paired clients from disk without requiring the host to be running.
pub fn load_paired_clients(data_dir_override: Option<&Path>) -> Result<Vec<PairedClient>> {
    let dir = host_data_dir(data_dir_override)?;
    let path = dir.join(deskstream_net::store::PAIRED_CLIENTS_FILE);
    if !path.exists() {
        return Ok(Vec::new());
    }
    Ok(PairedClients::load(path)?.list().to_vec())
}

/// Records a paired client on disk when the host is stopped, used when this device initiated
/// mutual pairing as a client.
pub fn add_paired_offline(
    data_dir_override: Option<&Path>,
    name: String,
    fingerprint: deskstream_net::identity::Fingerprint,
) -> Result<()> {
    let dir = host_data_dir(data_dir_override)?;
    let path = dir.join(deskstream_net::store::PAIRED_CLIENTS_FILE);
    Ok(PairedClients::load(path)?.add(name, fingerprint)?)
}

/// Removes a paired client on disk when the host is stopped.
pub fn unpair_offline(
    data_dir_override: Option<&Path>,
    fingerprint: deskstream_net::identity::Fingerprint,
) -> Result<bool> {
    let dir = host_data_dir(data_dir_override)?;
    let path = dir.join(deskstream_net::store::PAIRED_CLIENTS_FILE);
    if !path.exists() {
        return Ok(false);
    }
    Ok(PairedClients::load(path)?.remove(fingerprint)?)
}

/// Changes a paired client's clipboard sharing on disk when the host is stopped.
pub fn set_sharing_offline(
    data_dir_override: Option<&Path>,
    fingerprint: deskstream_net::identity::Fingerprint,
    sharing: deskstream_proto::share::Sharing,
) -> Result<bool> {
    let dir = host_data_dir(data_dir_override)?;
    let path = dir.join(deskstream_net::store::PAIRED_CLIENTS_FILE);
    if !path.exists() {
        return Ok(false);
    }
    Ok(PairedClients::load(path)?.set_sharing(fingerprint, sharing)?)
}

#[cfg(any(target_os = "macos", windows))]
pub use running::RunningHost;

#[cfg(any(target_os = "macos", windows))]
mod running {
    use std::net::{Ipv6Addr, SocketAddr};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{Context, Result};
    use deskstream_net::host::Host;
    use deskstream_net::identity::{Fingerprint, Identity};
    use deskstream_net::store::PairedClients;
    use deskstream_net::transport;
    use deskstream_proto::CloseCode;
    use deskstream_proto::control::Os;
    use tokio::task::JoinHandle;
    use tracing::info;

    use super::{HostConfig, build_runtime, default_host_name, host_data_dir};
    #[cfg(target_os = "macos")]
    use crate::control::KeepMadeDisplays;
    use crate::control::{self, HostInfo};

    /// A live in-process host. Dropping it ends any active session, closes the UDP endpoint,
    /// stops the control server and display watcher, releases any virtual displays and shuts down
    /// its dedicated network runtime.
    pub struct RunningHost {
        host: Host,
        endpoint: quinn::Endpoint,
        serve_task: JoinHandle<()>,
        control_task: JoinHandle<()>,
        fingerprint: Fingerprint,
        host_name: String,
        port: u16,
        #[cfg(target_os = "macos")]
        control_sock: std::path::PathBuf,
        #[cfg(target_os = "macos")]
        made: crate::mac::MadeDisplays,
        #[cfg(target_os = "macos")]
        _displays: crate::mac::DisplayPublisher,
        #[cfg(windows)]
        _displays: crate::win::DisplayPublisher,
        runtime: Option<tokio::runtime::Runtime>,
    }

    impl RunningHost {
        pub fn start(data_dir_override: Option<&Path>, config: HostConfig) -> Result<Self> {
            if let Some(conflict) = super::service_conflict_message() {
                anyhow::bail!("{conflict}");
            }
            let data = host_data_dir(data_dir_override)?;
            let identity_dir = deskstream_net::store::identity_dir(data_dir_override)?;
            let name = config
                .name
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(default_host_name);
            let identity = Identity::load_or_create(&identity_dir)?;
            let fingerprint = identity.fingerprint();
            let clients =
                PairedClients::load(data.join(deskstream_net::store::PAIRED_CLIENTS_FILE))?;
            let runtime = build_runtime()?;
            let handle = runtime.handle().clone();

            #[cfg(target_os = "macos")]
            let (os, machine, platform, made, keep_made, control_addr, control_sock) = {
                let platform = Arc::new(crate::mac::MacPlatform::new(
                    config.bitrate_mbps.map(|mbps| mbps * 1_000_000),
                    &data,
                ));
                let made = platform.made_displays();
                let keep_made = made
                    .available()
                    .then(|| Arc::new(made.clone()) as Arc<dyn control::KeepMadeDisplays>);
                let control_sock = data.join("control.sock");
                (
                    Os::MacOs,
                    crate::mac::machine(),
                    platform as Arc<dyn deskstream_net::host::HostPlatform>,
                    made,
                    keep_made,
                    control_sock.clone(),
                    control_sock,
                )
            };

            #[cfg(windows)]
            let (os, machine, platform, keep_made, control_addr) = {
                crate::win::enable_dpi_awareness();
                let platform = Arc::new(crate::win::WinPlatform::new(
                    config.bitrate_mbps.map(|mbps| mbps * 1_000_000),
                ));
                let control_addr = control::pipe_name()?;
                (
                    Os::Windows,
                    crate::win::machine(),
                    platform as Arc<dyn deskstream_net::host::HostPlatform>,
                    None,
                    control_addr,
                )
            };

            let host = Host::new(name.clone(), os, machine, clients, platform, handle.clone());
            let info = HostInfo {
                host_name: name.clone(),
                fingerprint: fingerprint.to_string(),
                port: config.port,
                keep_made,
            };
            let (listener, endpoint) = {
                let _guard = runtime.enter();
                let listener = control::bind(&control_addr)?;
                let listen = SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), config.port);
                let endpoint = transport::host_endpoint(&identity, listen)
                    .with_context(|| format!("cannot listen on UDP port {}", config.port))?;
                (listener, endpoint)
            };

            #[cfg(target_os = "macos")]
            let _displays = {
                let mtm = objc2::MainThreadMarker::new()
                    .context("hosting on macOS must start on the main thread")?;
                if let Some(keep) = config.keep_made_displays
                    && made.available()
                    && made.keeps() != keep
                    && let Err(error) = made.set_keep(&host, keep)
                {
                    tracing::warn!("could not apply keep_made_displays: {error}");
                }
                made.restore();
                crate::mac::publish_displays(mtm, host.clone(), made.clone())
            };

            #[cfg(windows)]
            let _displays = crate::win::publish_displays(host.clone());

            let control_task = handle.spawn(control::serve(listener, host.clone(), info));
            let serving = host.clone();
            let serve_endpoint = endpoint.clone();
            let serve_task = handle.spawn(async move { serving.serve(serve_endpoint).await });
            info!(
                %name,
                port = config.port,
                fingerprint = %fingerprint.short(),
                "in-app host listening"
            );

            Ok(Self {
                host,
                endpoint,
                serve_task,
                control_task,
                fingerprint,
                host_name: name,
                port: config.port,
                #[cfg(target_os = "macos")]
                control_sock,
                #[cfg(target_os = "macos")]
                made,
                _displays,
                runtime: Some(runtime),
            })
        }

        pub fn host(&self) -> &Host {
            &self.host
        }

        pub fn fingerprint(&self) -> Fingerprint {
            self.fingerprint
        }

        pub fn host_name(&self) -> &str {
            &self.host_name
        }

        pub fn port(&self) -> u16 {
            self.port
        }

        #[cfg(target_os = "macos")]
        pub fn set_keep_made_displays(&self, keep: bool) -> Result<(), String> {
            self.made.set_keep(&self.host, keep)
        }
    }

    impl Drop for RunningHost {
        fn drop(&mut self) {
            info!(port = self.port, "stopping in-app host");
            self.host.close_pairing();
            self.host.disconnect();
            self.endpoint
                .close((CloseCode::Normal as u32).into(), b"host stopped");
            self.control_task.abort();
            self.serve_task.abort();
            #[cfg(target_os = "macos")]
            {
                self.made.shutdown();
                let _ = std::fs::remove_file(&self.control_sock);
            }
            if let Some(runtime) = self.runtime.take() {
                if tokio::runtime::Handle::try_current().is_ok() {
                    runtime.shutdown_background();
                } else {
                    runtime.shutdown_timeout(Duration::from_secs(2));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use deskstream_net::identity::Fingerprint;
    use deskstream_proto::share::Sharing;

    use super::*;

    #[test]
    fn mac_permissions_require_screen_recording_and_accessibility_only() {
        assert!(!MacPermissions::default().all_required());
        assert!(
            !MacPermissions {
                screen_recording: true,
                accessibility: false,
                blackhole: true,
            }
            .all_required()
        );
        assert!(
            !MacPermissions {
                screen_recording: false,
                accessibility: true,
                blackhole: true,
            }
            .all_required()
        );
        assert!(
            MacPermissions {
                screen_recording: true,
                accessibility: true,
                blackhole: false,
            }
            .all_required()
        );
    }

    #[test]
    fn display_address_omits_default_port_and_keeps_custom_port() {
        assert_eq!(
            display_address(Some("192.0.2.21"), deskstream_proto::DEFAULT_PORT),
            "192.0.2.21"
        );
        assert_eq!(
            display_address(Some("192.0.2.21"), 9000),
            "192.0.2.21:9000"
        );
        assert_eq!(
            display_address(None, deskstream_proto::DEFAULT_PORT),
            "Port 7420"
        );
    }

    #[test]
    fn offline_pairings_helpers_work_with_data_dir_override() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_existing_pairings(Some(dir.path())));
        assert!(load_paired_clients(Some(dir.path())).unwrap().is_empty());

        let fp = Fingerprint([7; 32]);
        add_paired_offline(Some(dir.path()), "Office PC".into(), fp).unwrap();

        assert!(has_existing_pairings(Some(dir.path())));
        let listed = load_paired_clients(Some(dir.path())).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Office PC");
        assert!(listed[0].share_clipboard);

        assert!(set_sharing_offline(Some(dir.path()), fp, Sharing { clipboard: false }).unwrap());
        let listed = load_paired_clients(Some(dir.path())).unwrap();
        assert!(!listed[0].share_clipboard);

        assert!(unpair_offline(Some(dir.path()), fp).unwrap());
        assert!(!has_existing_pairings(Some(dir.path())));
    }

    #[test]
    fn host_runtime_uses_between_two_and_four_workers() {
        assert_eq!(host_worker_threads(1), 2);
        assert_eq!(host_worker_threads(2), 2);
        assert_eq!(host_worker_threads(3), 3);
        assert_eq!(host_worker_threads(4), 4);
        assert_eq!(host_worker_threads(16), 4);

        let runtime = build_runtime().unwrap();
        let name = runtime.block_on(async {
            tokio::spawn(async { std::thread::current().name().unwrap_or("").to_owned() })
                .await
                .unwrap()
        });
        assert_eq!(name, "deskstream-host");
        runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    }
}
