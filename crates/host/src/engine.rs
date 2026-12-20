//! Host engine for the launcher, foreground CLI and Windows service worker. It starts and stops hosting,
//! keeps the local control channel answering while running, and exposes host status, paired
//! clients and LAN address helpers.

use std::net::{IpAddr, UdpSocket};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use deskstream_net::store::{PairedClient, PairedClients};

/// Worker count for the host's dedicated Tokio runtime: at least 2 so QUIC I/O, video sends,
/// control/input and background transfers never serialize on one thread, capped at 4 so high-core
/// machines do not spawn excess idle threads in standalone hosts.
pub fn host_worker_threads(parallelism: usize) -> usize {
    parallelism.clamp(2, 4)
}

/// Builds the dedicated multi-threaded Tokio runtime used by standalone hosting, with
/// elevated OS scheduling priority on macOS (`QOS_CLASS_USER_INTERACTIVE`) and Windows
/// (`THREAD_PRIORITY_ABOVE_NORMAL`).
pub fn build_runtime() -> Result<tokio::runtime::Runtime> {
    let workers = host_worker_threads(
        std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(2),
    );
    network_runtime(workers)
}

/// Two workers keep the launcher responsive while sharing QUIC I/O with its host.
pub fn launcher_runtime() -> Result<tokio::runtime::Runtime> {
    network_runtime(2)
}

fn network_runtime(workers: usize) -> Result<tokio::runtime::Runtime> {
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
    /// Only a supervised worker may start while the Windows service is active.
    #[cfg(any(windows, test))]
    pub service_worker: Option<ServiceWorker>,
}

#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceWorker {
    pub owner_sid: Option<String>,
    pub stop_event: String,
}

impl HostConfig {
    #[cfg(any(target_os = "macos", windows, test))]
    pub(crate) fn host_name(&self) -> String {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(default_host_name)
    }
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

#[cfg(any(target_os = "macos", all(unix, test)))]
pub(crate) fn control_socket_path(data: &Path) -> PathBuf {
    data.join("control.sock")
}

// Only a successful bind owns the path. Also unlink it if later startup steps fail.
#[cfg(any(target_os = "macos", all(unix, test)))]
struct ControlSocket(PathBuf);

#[cfg(any(target_os = "macos", all(unix, test)))]
impl ControlSocket {
    fn bind(data: &Path) -> Result<(tokio::net::UnixListener, Self), crate::control::ControlError> {
        let path = control_socket_path(data);
        let listener = crate::control::bind(&path)?;
        Ok((listener, Self(path)))
    }
}

#[cfg(any(target_os = "macos", all(unix, test)))]
impl Drop for ControlSocket {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.0.display(), %error, "could not remove control socket");
        }
    }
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

    use super::{HostConfig, build_runtime, host_data_dir};
    #[cfg(target_os = "macos")]
    use crate::control::KeepMadeDisplays;
    use crate::control::{self, HostInfo};

    /// A live in-process host. Dropping it ends any active session, closes the UDP endpoint,
    /// stops the control server and display watcher, releases any virtual displays and shuts down
    /// the runtime if the host owns it.
    pub struct RunningHost {
        host: Host,
        endpoint: Option<quinn::Endpoint>,
        serve_task: JoinHandle<()>,
        control_task: JoinHandle<()>,
        fingerprint: Fingerprint,
        host_name: String,
        port: u16,
        #[cfg(target_os = "macos")]
        control_socket: Option<super::ControlSocket>,
        #[cfg(target_os = "macos")]
        mtm: objc2::MainThreadMarker,
        #[cfg(windows)]
        stop_event: Option<String>,
        #[cfg(target_os = "macos")]
        made: crate::mac::MadeDisplays,
        #[cfg(target_os = "macos")]
        _displays: crate::mac::DisplayPublisher,
        #[cfg(windows)]
        _displays: crate::win::DisplayPublisher,
        runtime: Option<tokio::runtime::Runtime>,
        handle: tokio::runtime::Handle,
    }

    impl RunningHost {
        pub fn start(data_dir_override: Option<&Path>, config: HostConfig) -> Result<Self> {
            let runtime = build_runtime()?;
            let mut host =
                Self::start_with_runtime(data_dir_override, config, runtime.handle().clone())?;
            host.runtime = Some(runtime);
            Ok(host)
        }

        /// The caller keeps the runtime alive until the host has stopped.
        pub fn start_with_runtime(
            data_dir_override: Option<&Path>,
            config: HostConfig,
            handle: tokio::runtime::Handle,
        ) -> Result<Self> {
            #[cfg(target_os = "macos")]
            let mtm = objc2::MainThreadMarker::new()
                .context("hosting on macOS must start on the main thread")?;
            #[cfg(windows)]
            if config.service_worker.is_none()
                && let Some(conflict) = super::service_conflict_message()
            {
                anyhow::bail!("{conflict}");
            }
            let data = host_data_dir(data_dir_override)?;
            let identity_dir = deskstream_net::store::identity_dir(data_dir_override)?;
            let name = config.host_name();
            let identity = Identity::load_or_create(&identity_dir)?;
            let fingerprint = identity.fingerprint();
            let clients =
                PairedClients::load(data.join(deskstream_net::store::PAIRED_CLIENTS_FILE))?;

            // Claim the control channel before QUIC or restoring any virtual displays.
            let guard = handle.enter();
            #[cfg(target_os = "macos")]
            // Locals drop in reverse order on a UDP bind error. Unlink before closing the listener.
            let (listener, control_socket) = super::ControlSocket::bind(&data)?;
            #[cfg(windows)]
            let listener = {
                let owner = config
                    .service_worker
                    .as_ref()
                    .and_then(|worker| worker.owner_sid.as_deref());
                control::bind_for_user(&control::pipe_name_for_owner(owner)?, owner)?
            };
            let listen = SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), config.port);
            let endpoint = transport::host_endpoint(&identity, listen)
                .with_context(|| format!("cannot listen on UDP port {}", config.port))?;
            drop(guard);

            let bitrate = config.bitrate_mbps.map(|mbps| mbps * 1_000_000);
            #[cfg(target_os = "macos")]
            let (os, machine, platform, made, keep_made) = {
                let platform = Arc::new(crate::mac::MacPlatform::new(bitrate, &data));
                let made = platform.made_displays();
                let keep_made = made
                    .available()
                    .then(|| Arc::new(made.clone()) as Arc<dyn KeepMadeDisplays>);
                (Os::MacOs, crate::mac::machine(), platform, made, keep_made)
            };

            #[cfg(windows)]
            let (os, machine, platform, keep_made) = {
                crate::win::enable_dpi_awareness();
                let platform = Arc::new(crate::win::WinPlatform::new(bitrate, &data));
                (Os::Windows, crate::win::machine(), platform, None)
            };

            let host = Host::new(name.clone(), os, machine, clients, platform, handle.clone());
            let info = HostInfo {
                host_name: name.clone(),
                fingerprint: fingerprint.to_string(),
                port: config.port,
                keep_made,
            };

            #[cfg(target_os = "macos")]
            let _displays = {
                if let Some(keep) = config.keep_made_displays
                    && made.available()
                    && made.keeps() != keep
                    && let Err(error) = made.set_keep(keep)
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
                "host listening"
            );

            Ok(Self {
                host,
                endpoint: Some(endpoint),
                serve_task,
                control_task,
                fingerprint,
                host_name: name,
                port: config.port,
                #[cfg(target_os = "macos")]
                control_socket: Some(control_socket),
                #[cfg(target_os = "macos")]
                mtm,
                #[cfg(windows)]
                stop_event: config.service_worker.map(|worker| worker.stop_event),
                #[cfg(target_os = "macos")]
                made,
                _displays,
                runtime: None,
                handle,
            })
        }

        /// Keep the CLI host alive until Quit or a process stop request, then drop it.
        #[cfg(target_os = "macos")]
        pub(crate) fn wait(self) -> Result<()> {
            let runtime = &self.handle;
            let signals = {
                let _guard = runtime.enter();
                watch_stop_signals().context("cannot watch host stop signals")?
            };
            runtime.spawn(signals);
            crate::mac::app::run(self.mtm, self.host.clone(), self.made.clone());
            Ok(())
        }

        #[cfg(windows)]
        pub(crate) fn wait(mut self) -> Result<()> {
            let runtime = &self.handle;
            let stop_event = self.stop_event.take();
            runtime.block_on(async {
                tokio::select! {
                    result = windows_stop(stop_event) => result,
                    result = &mut self.serve_task => result.context("host server failed"),
                }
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
            self.made.set_keep(keep)
        }
    }

    #[cfg(target_os = "macos")]
    fn watch_stop_signals() -> std::io::Result<impl Future<Output = ()>> {
        use tokio::signal::unix::{SignalKind, signal};

        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        Ok(async move {
            // Tokio owns these signals for the rest of the process, even after a receiver drops.
            loop {
                tokio::select! {
                    Some(()) = interrupt.recv() => (),
                    Some(()) = terminate.recv() => (),
                    Some(()) = hangup.recv() => (),
                    else => break,
                }
                crate::mac::app::request_stop();
            }
        })
    }

    #[cfg(windows)]
    async fn windows_stop(stop_event: Option<String>) -> Result<()> {
        if let Some(name) = stop_event {
            let (send, stopped) = tokio::sync::oneshot::channel();
            crate::win::service::watch_stop_event(name, move || {
                // A closed receiver means the host has already stopped.
                let _ = send.send(());
            })?;
            stopped.await.context("lost the service stop watcher")?;
        } else {
            let mut interrupt = tokio::signal::windows::ctrl_c()?;
            let mut close = tokio::signal::windows::ctrl_close()?;
            tokio::select! {
                _ = interrupt.recv() => (),
                _ = close.recv() => (),
            }
        }
        Ok(())
    }

    impl Drop for RunningHost {
        fn drop(&mut self) {
            info!(port = self.port, "stopping host");
            self.host.close_pairing();
            self.host.disconnect();
            let endpoint = self.endpoint.take();
            if let Some(endpoint) = &endpoint {
                endpoint.close((CloseCode::Normal as u32).into(), b"host stopped");
            }
            #[cfg(target_os = "macos")]
            {
                self.made.shutdown();
                // Unlink while still listening so a replacement cannot lose its socket.
                self.control_socket.take();
            }
            self.control_task.abort();
            self.serve_task.abort();
            // A settings change may immediately bind the same port and control pipe.
            // With a shared runtime, cancellation alone leaves both alive until polled.
            if self.runtime.is_none() && tokio::runtime::Handle::try_current().is_err() {
                self.handle.block_on(async {
                    // Both tasks were explicitly aborted above.
                    let _ = tokio::join!(&mut self.control_task, &mut self.serve_task);
                    if let Some(endpoint) = endpoint {
                        if tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle())
                            .await
                            .is_err()
                        {
                            tracing::warn!(port = self.port, "timed out draining host connections");
                        }
                        // Quinn keeps the first rebound socket in `prev_socket` until the driver
                        // polls; rebinding twice drops the bound host port synchronously before
                        // `Drop` returns so an immediate restart on the same port cannot race.
                        for _ in 0..2 {
                            match std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)) {
                                Ok(socket) => {
                                    if let Err(error) = endpoint.rebind(socket) {
                                        tracing::warn!(
                                            %error,
                                            port = self.port,
                                            "could not release host UDP socket synchronously"
                                        );
                                        break;
                                    }
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        %error,
                                        port = self.port,
                                        "could not bind temporary socket to release host port"
                                    );
                                    break;
                                }
                            }
                        }
                        drop(endpoint);
                    }
                });
            } else {
                drop(endpoint);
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

    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_host_that_bound_the_socket_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sock");
        let (listener, owner) = ControlSocket::bind(dir.path()).unwrap();
        assert!(matches!(
            ControlSocket::bind(dir.path()),
            Err(crate::control::ControlError::AlreadyRunning)
        ));
        assert!(path.exists());
        drop(owner);
        assert!(!path.exists());
        drop(listener);
        {
            // A later startup failure drops both locals without constructing RunningHost.
            let (_listener, _owner) = ControlSocket::bind(dir.path()).unwrap();
            assert!(path.exists());
        }
        assert!(!path.exists());
    }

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
    fn launcher_shares_two_workers() {
        let runtime = launcher_runtime().unwrap();
        assert_eq!(runtime.metrics().num_workers(), 2);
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
