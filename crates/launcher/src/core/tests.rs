#![allow(clippy::unwrap_used)]

use std::cell::{Cell, RefCell};
use std::fs;
use std::rc::Rc;

use deskstream_client::Report;
use deskstream_proto::control::{DisplayId, StreamInfo, VideoFormat};
use deskstream_proto::share::Sharing;
use deskstream_update::Version;

use deskstream_net::NetError;

use crate::rows::{Action, Observation};
use crate::ui::UpdateStage;
use tempfile::TempDir;

use super::*;

struct Host {
    data: Data,
    running: bool,
    start_error: Option<String>,
    syncs: usize,
    snapshots: Cell<usize>,
    pin: Cell<bool>,
    active: Cell<Option<Fingerprint>>,
    addresses: HashMap<Fingerprint, IpAddr>,
}

impl HostControl for Host {
    fn sync(&mut self, settings: &Settings) {
        self.syncs += 1;
        self.running = settings.host.enabled && self.start_error.is_none();
        if !self.running {
            self.pin.set(false);
        }
    }

    fn snapshot(&self, settings: &Settings) -> HostSnapshot {
        self.snapshots.set(self.snapshots.get() + 1);
        HostSnapshot {
            clients: self
                .data
                .paired_clients()
                .map(|clients| clients.list().to_vec()),
            active: self.active.get(),
            addresses: self.addresses.clone(),
            state: HostViewState {
                enabled: settings.host.enabled,
                running: self.running,
                error: self.start_error.clone(),
                pairing_pin: self.pin.get().then(|| "123 456".to_owned()),
                ..Default::default()
            },
        }
    }

    fn open_pairing(&self) -> bool {
        self.pin.set(self.running);
        self.running
    }

    fn cancel_pairing(&self) {
        self.pin.set(false);
    }
    fn disconnect(&self) {
        self.active.set(None);
    }

    fn set_clipboard(&self, fingerprint: Fingerprint, share: bool) -> Result<()> {
        assert!(
            self.data
                .paired_clients()?
                .set_sharing(fingerprint, Sharing { clipboard: share })?
        );
        Ok(())
    }

    fn add_paired(&self, peer: &KnownHost) -> Result<()> {
        Ok(self
            .data
            .paired_clients()?
            .add(peer.name.clone(), peer.fingerprint)?)
    }

    fn unpair(&self, fingerprint: Fingerprint) -> Result<()> {
        self.data.paired_clients()?.remove(fingerprint)?;
        if self.active.get() == Some(fingerprint) {
            self.disconnect();
        }
        Ok(())
    }
}

#[derive(Default)]
struct Network {
    starts: Cell<u32>,
    stops: Rc<Cell<u32>>,
    pair_requests: Cell<u32>,
    watches: RefCell<Vec<Watching>>,
}

/// A watch the launcher started, by its id: the address it began at, and where else it looks.
struct Watching {
    address: String,
    elsewhere: Option<String>,
}

impl Connections for Network {
    type Watch = usize;
    fn watch(&self, id: u64, host: KnownHost) -> usize {
        let mut watches = self.watches.borrow_mut();
        assert_eq!(id, watches.len() as u64);
        watches.push(Watching {
            address: host.address,
            elsewhere: None,
        });
        watches.len() - 1
    }
    fn look_elsewhere(&self, watch: &usize, address: Option<String>) {
        self.watches.borrow_mut()[*watch].elsewhere = address;
    }
    fn pair(&self, address: String, _: settings::Host, pin: Pin) {
        assert_eq!(address, "pc.local");
        assert_eq!(pin, "123456".parse().unwrap());
        self.pair_requests.set(self.pair_requests.get() + 1);
    }

    fn start(&self, _: &str) -> Result<Box<dyn FnOnce()>> {
        self.starts.set(self.starts.get() + 1);
        let stops = self.stops.clone();
        Ok(Box::new(move || stops.set(stops.get() + 1)))
    }
}

#[derive(Default)]
struct Os {
    mac: bool,
    permissions: MacPermissions,
    opened: Cell<bool>,
}

impl System for Os {
    fn is_mac(&self) -> bool {
        self.mac
    }
    fn permissions(&self) -> MacPermissions {
        self.permissions
    }
    fn open_screen_recording(&self) {
        self.opened.set(true);
    }
    fn open_accessibility(&self) {}
    fn starts_at_sign_in(&self) -> bool {
        false
    }
    fn start_at_sign_in(&self, _: bool) -> Result<()> {
        Ok(())
    }
    fn sound_devices(&self) -> Result<(DeviceList, DeviceList)> {
        Ok(Default::default())
    }
}

#[derive(Default)]
struct Releases {
    checks: Cell<u32>,
    downloads: RefCell<Vec<Version>>,
    /// Whether each install was allowed to end the service's session.
    installs: RefCell<Vec<bool>>,
    relaunches: Cell<u32>,
    cannot_relaunch: Cell<bool>,
}

impl Updater for Releases {
    fn check(&self) {
        self.checks.set(self.checks.get() + 1);
    }
    fn download(&self, version: &Version) {
        self.downloads.borrow_mut().push(version.clone());
    }
    fn install(&self, ends_service_session: bool) {
        self.installs.borrow_mut().push(ends_service_session);
    }
    fn relaunch(&self) -> Result<()> {
        self.relaunches.set(self.relaunches.get() + 1);
        if self.cannot_relaunch.get() {
            anyhow::bail!("open failed");
        }
        Ok(())
    }
}

type App = Launcher<Host, Network, Os, Releases>;

fn data(dir: &TempDir) -> Data {
    Data::open(Some(dir.path().to_owned())).unwrap()
}

fn launch(dir: &TempDir, mac: bool) -> App {
    let data = data(dir);
    let host = Host {
        data: data.clone(),
        running: false,
        start_error: None,
        syncs: 0,
        snapshots: Cell::default(),
        pin: Cell::default(),
        active: Cell::default(),
        addresses: HashMap::new(),
    };
    let settings = data.settings();
    Launcher::new(
        data,
        settings,
        host,
        Network::default(),
        Os {
            mac,
            ..Default::default()
        },
        Releases::default(),
    )
    .unwrap()
}

fn peer(address: &str, id: u8) -> KnownHost {
    KnownHost {
        name: format!("Device {id}"),
        address: address.into(),
        fingerprint: Fingerprint([id; 32]),
    }
}

fn event(peer: &KnownHost) -> PairedPeer {
    PairedPeer {
        name: peer.name.clone(),
        fingerprint: peer.fingerprint,
        host_address: Some(peer.address.clone()),
    }
}

fn grant(app: &mut App) {
    app.os.permissions.screen_recording = true;
    app.os.permissions.accessibility = true;
    app.continue_permissions();
}

#[test]
fn first_run_polls_only_while_visible_and_resumes_before_opening_a_pin() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, true);
    assert_eq!(app.page(), Page::Setup);
    assert_eq!(app.step(), SetupStep::Role);
    assert!(!app.show_on_start(true));
    app.open();
    app.choose_role(true);
    assert!(app.poll_permissions());
    app.continue_permissions();
    assert!(!app.host.running);
    app.close();
    assert!(!app.poll_permissions());
    app.open();
    assert!(app.poll_permissions());
    app.open_screen_recording();
    assert!(app.os.opened.get());
    assert!(app.data.settings().unwrap().general.resume_mac_permissions);
    drop(app);

    let mut app = launch(&dir, true);
    assert!(app.first_run());
    assert_eq!(app.step(), SetupStep::Permissions);
    app.open();
    grant(&mut app);
    assert!(!app.poll_permissions());
    assert!(app.host.running);
    assert_eq!(app.step(), SetupStep::Ready);
    assert_eq!(
        app.snapshot().state.pairing_remaining_secs,
        Some(PAIRING_WINDOW.as_secs())
    );
    assert!(!app.data.settings().unwrap().general.resume_mac_permissions);
    app.done();
    assert_eq!(app.page(), Page::Hosts);
    assert!(app.data.settings().unwrap().general.setup_completed);
    app.cancel_pairing();
    assert!(app.snapshot().state.pairing_remaining_secs.is_none());
}

fn away() -> Observation {
    Observation::Failed(NetError::Closed(deskstream_proto::CloseCode::Normal))
}

#[test]
fn a_device_seen_elsewhere_is_looked_for_there_and_keeps_its_pairing() {
    let dir = tempfile::tempdir().unwrap();
    let (mac, other) = (peer("10.0.0.5:9000", 1), peer("10.0.0.7", 2));
    let mut known = data(&dir).known_hosts().unwrap();
    known.add(mac.clone()).unwrap();
    known.add(other.clone()).unwrap();
    let mut app = launch(&dir, false);
    app.edit(|settings| settings.general.on_open = OnOpen::ConnectLast);
    app.remembered
        .used(&mac.address, std::time::SystemTime::now());
    app.connect_on_open();

    let ip = |last| IpAddr::from([10, 0, 0, last]);
    app.host.addresses.insert(mac.fingerprint, ip(6));
    app.host.addresses.insert(other.fingerprint, ip(7));
    app.host_changed(None);
    let elsewhere =
        |app: &App, watch: usize| app.connections.watches.borrow()[watch].elsewhere.clone();
    assert_eq!(elsewhere(&app, 0).as_deref(), Some("10.0.0.6:9000"));
    assert_eq!(elsewhere(&app, 1), None, "it is where it should be");

    app.observe(0, Observation::Moved("10.0.0.6:9000".into()));
    assert_eq!(elsewhere(&app, 0), None);
    let moved = KnownHost {
        address: "10.0.0.6:9000".into(),
        ..mac.clone()
    };
    assert_eq!(
        data(&dir).known_hosts().unwrap().list(),
        [moved, other.clone()]
    );
    assert_eq!(app.entries().next().unwrap().known.address, "10.0.0.6:9000");
    assert!(app.remembered.last_used(&mac.address).is_none());
    assert_eq!(app.remembered.last_address(), Some("10.0.0.6:9000"));
    assert_eq!(app.connect_when_seen.as_deref(), Some("10.0.0.6:9000"));
}

#[test]
fn a_device_paired_at_two_addresses_keeps_both() {
    let dir = tempfile::tempdir().unwrap();
    let mut known = data(&dir).known_hosts().unwrap();
    known.add(peer("10.0.0.5", 1)).unwrap();
    known.add(peer("100.64.0.5", 1)).unwrap();
    let mut app = launch(&dir, false);
    let vpn = IpAddr::from([100, 64, 0, 5]);
    app.host.addresses.insert(Fingerprint([1; 32]), vpn);
    app.host_changed(None);
    for watching in app.connections.watches.borrow().iter() {
        assert_eq!(watching.elsewhere, None, "{}", watching.address);
    }
}

#[test]
fn only_one_of_two_entries_for_a_device_follows_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut known = data(&dir).known_hosts().unwrap();
    known.add(peer("10.0.0.5", 1)).unwrap();
    known.add(peer("100.64.0.5", 1)).unwrap();
    let mut app = launch(&dir, false);
    let new = IpAddr::from([10, 0, 0, 6]);
    app.host.addresses.insert(Fingerprint([1; 32]), new);
    app.host_changed(None);
    // Both watches found it before either was told that the other had.
    app.observe(0, Observation::Moved("10.0.0.6".into()));
    app.observe(1, Observation::Moved("10.0.0.6".into()));
    let addresses: Vec<_> = app.entries().map(|e| e.known.address.clone()).collect();
    assert_eq!(addresses, ["10.0.0.6", "100.64.0.5"]);
    let watches = app.connections.watches.borrow();
    assert_eq!(watches.len(), 3, "the second starts over");
    assert_eq!(watches[2].address, "100.64.0.5");
    assert_eq!(watches[2].elsewhere, None);
}

#[test]
fn checking_again_starts_over_and_ignores_the_old_watch() {
    let dir = tempfile::tempdir().unwrap();
    let mac = peer("10.0.0.5", 1);
    data(&dir).known_hosts().unwrap().add(mac.clone()).unwrap();
    let mut app = launch(&dir, false);
    app.host
        .addresses
        .insert(mac.fingerprint, IpAddr::from([10, 0, 0, 6]));
    app.observe(0, away());
    let action = |app: &App| app.entries().next().unwrap().action();
    assert_eq!(action(&app), Some(Action::CheckAgain));
    app.refresh_host();
    app.act(0);
    assert_eq!(action(&app), Some(Action::Connect), "it is being checked");
    {
        let watches = app.connections.watches.borrow();
        assert_eq!(watches.len(), 2);
        assert_eq!(watches[1].address, mac.address);
        assert_eq!(watches[1].elsewhere.as_deref(), Some("10.0.0.6"));
    }
    app.observe(0, away());
    assert_eq!(action(&app), Some(Action::Connect));
    app.observe(1, away());
    assert_eq!(action(&app), Some(Action::CheckAgain));
}

#[test]
fn standalone_checklist_keeps_its_origin_and_restarts_with_back_to_home() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, true);
    app.choose_role(false);
    app.open_section(Section::Host);
    app.toggle_host(true);
    assert_eq!(app.step(), SetupStep::Permissions);
    assert!(!app.first_run());
    app.leave_permissions(false);
    assert_eq!(app.page(), Page::Host);
    assert_eq!(app.host_return_page(), Page::Settings);
    app.open_permissions();
    app.open_screen_recording();
    drop(app);

    let mut app = launch(&dir, true);
    assert_eq!(app.page(), Page::Setup);
    assert!(!app.first_run());
    assert!(app.show_on_start(true));
    assert_eq!(app.host_return_page(), Page::Hosts);
    grant(&mut app);
    assert_eq!(app.page(), Page::Host);
    assert!(app.host.running);
    assert!(!app.host.pin.get());
    assert!(!app.data.settings().unwrap().general.resume_mac_permissions);
    app.os.permissions.accessibility = false;
    app.header_clicked();
    assert_eq!(app.page(), Page::Setup);
    assert!(app.snapshot().state.permissions_missing);
    let syncs = app.host.syncs;
    grant(&mut app);
    assert_eq!(app.page(), Page::Host);
    assert!(!app.snapshot().state.permissions_missing);
    assert_eq!(app.snapshot().state.header_badge().0, "Hosting");
    assert_eq!(app.snapshot().state.status_card().0, "LISTENING");
    assert_eq!(app.system().host_summary, "On");
    assert_eq!(app.host.syncs, syncs);

    app.open_permissions();
    app.os.permissions.accessibility = false;
    app.leave_permissions(true);
    assert!(app.host.running);
    assert!(app.snapshot().state.permissions_missing);
    assert_eq!(app.system().host_summary, "Permissions needed");
}

#[test]
fn back_clears_resume_and_skip_finishes_as_client_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, true);
    app.choose_role(true);
    app.open_screen_recording();
    app.leave_permissions(false);
    assert_eq!(app.step(), SetupStep::Role);
    assert!(!app.data.settings().unwrap().general.resume_mac_permissions);
    app.choose_role(true);
    app.leave_permissions(true);
    assert_eq!(app.page(), Page::Hosts);
    assert!(!app.host.running);
    assert!(app.data.settings().unwrap().general.setup_completed);
}

#[test]
fn windows_starts_host_without_mac_permissions_and_upgrades_preserve_roles() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.choose_role(true);
    assert_eq!(app.step(), SetupStep::Ready);
    assert!(app.host.pin.get());

    for incoming in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let remote = peer("desktop", 1);
        let data = data(&dir);
        if incoming {
            data.paired_clients()
                .unwrap()
                .add(remote.name, remote.fingerprint)
                .unwrap();
        } else {
            data.known_hosts().unwrap().add(remote).unwrap();
        }
        let app = launch(&dir, false);
        assert_eq!(app.page(), Page::Hosts);
        assert!(data.settings().unwrap().general.setup_completed);
        assert_eq!(app.host.running, incoming);
    }
}

#[test]
fn mutual_pairing_connects_two_stores_and_both_removal_paths_clear_the_device() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let mut client = launch(&a, false);
    let mut server = launch(&b, false);
    client.choose_role(false);
    server.choose_role(true);
    server.done();
    let pc = peer("pc.local", 1);
    let mac = peer("10.0.0.2", 2);
    client.pair(" pc.local ", "bad");
    assert!(client.take_updates().pair_error.is_some());
    client.pair(" pc.local ", "123 456");
    client.pair("pc.local", "123456");
    assert_eq!(client.connections.pair_requests.get(), 1);
    server.host.add_paired(&mac).unwrap();
    server.host_changed(Some(event(&mac)));
    client.paired("pc.local", Ok(pc.clone()));
    for (app, remote) in [(&mut client, &pc), (&mut server, &mac)] {
        assert_eq!(
            app.data.known_hosts().unwrap().list(),
            std::slice::from_ref(remote)
        );
        assert!(
            app.data
                .paired_clients()
                .unwrap()
                .find(remote.fingerprint)
                .is_some()
        );
        app.open_device(0);
        app.rename("Office");
        assert_eq!(app.device(), Some(remote.fingerprint));
        assert!(
            app.data
                .settings()
                .unwrap()
                .devices
                .contains_key(&remote.fingerprint)
        );
    }
    server.host.active.set(Some(mac.fingerprint));
    server.unpair(mac.fingerprint);
    assert_eq!(server.host.active.get(), None);
    client.forget(0);
    for app in [client, server] {
        assert_eq!(app.device(), None);
        assert!(app.data.known_hosts().unwrap().list().is_empty());
        assert!(app.data.paired_clients().unwrap().list().is_empty());
        assert!(app.data.settings().unwrap().devices.is_empty());
        assert_eq!(app.entries().count(), 0);
    }
}

#[test]
fn failed_mutual_write_retries_until_saved_and_never_replays_after_ack() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.choose_role(true);
    let a = peer("first", 1);
    let b = peer("second", 2);
    // Block the store's atomic temporary write without preventing reads, even as root.
    let blocked = dir
        .path()
        .join(format!(".known_hosts.json.{}.tmp", std::process::id()));
    fs::create_dir(&blocked).unwrap();
    for peer in [&a, &b] {
        app.host.add_paired(peer).unwrap();
        app.host_changed(Some(event(peer)));
        assert!(
            app.take_updates()
                .notice
                .unwrap()
                .contains("known_hosts.json")
        );
    }
    assert_eq!(app.entries().count(), 0);
    app.refresh_host();
    assert!(app.data.known_hosts().unwrap().list().is_empty());
    fs::remove_dir(blocked).unwrap();

    // An unreadable offline client list cannot confirm either trust or revocation.
    let path = dir.path().join("host/paired-clients.json");
    let clients = fs::read(&path).unwrap();
    fs::write(&path, "broken").unwrap();
    app.toggle_host(false);
    assert!(app.snapshot().clients().is_empty());
    assert!(app.data.known_hosts().unwrap().list().is_empty());
    fs::write(path, clients).unwrap();
    app.retell();
    assert_eq!(
        app.data.known_hosts().unwrap().list(),
        [a.clone(), b.clone()]
    );
    assert_eq!(app.entries().count(), 2);
    app.data.known_hosts().unwrap().remove(&a.address).unwrap();
    app.host_changed(None);
    assert_eq!(app.data.known_hosts().unwrap().list(), [b]);
}

#[test]
fn unpair_cancels_pending_and_delayed_mutual_events() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    let peer = peer("pc", 1);
    app.host.add_paired(&peer).unwrap();
    let path = dir.path().join("known_hosts.json");
    fs::write(&path, "bad").unwrap();
    app.host_changed(Some(event(&peer)));
    app.unpair(peer.fingerprint);
    assert!(app.data.paired_clients().unwrap().list().is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), "bad");
    fs::remove_file(path).unwrap();
    app.host_changed(Some(event(&peer)));
    app.retell();
    assert!(app.data.known_hosts().unwrap().list().is_empty());
}

#[test]
fn home_uses_disk_aliases_and_host_unpair_removes_all_remaining_addresses() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    let a = peer("first", 1);
    let b = peer("second", 2);
    app.paired("first", Ok(a.clone()));
    app.paired("second", Ok(b.clone()));
    app.open_device(0);
    app.rename("Office");
    for alias in ["office", "office.local"] {
        app.data.known_hosts().unwrap().add(peer(alias, 1)).unwrap();
    }
    app.forget(0);
    assert_eq!(app.device(), Some(a.fingerprint));
    assert!(
        app.data
            .settings()
            .unwrap()
            .devices
            .contains_key(&a.fingerprint)
    );
    assert!(
        app.data
            .paired_clients()
            .unwrap()
            .find(a.fingerprint)
            .is_some()
    );
    // Re-pairing moves A behind B on disk before the UI receives its update.
    app.host.add_paired(&a).unwrap();
    app.clipboard(a.fingerprint, false);
    let clients = app.data.paired_clients().unwrap();
    assert!(!clients.find(a.fingerprint).unwrap().share_clipboard);
    assert!(clients.find(b.fingerprint).unwrap().share_clipboard);
    app.unpair(a.fingerprint);
    assert_eq!(app.device(), None);
    assert_eq!(app.data.known_hosts().unwrap().list(), [b]);
    assert!(app.data.settings().unwrap().devices.is_empty());
}

#[test]
fn one_session_until_child_exit_even_after_disconnect_and_no_removal_while_busy() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    let a = peer("first", 1);
    app.paired("first", Ok(a.clone()));
    app.paired("second", Ok(peer("second", 2)));
    app.act(0);
    app.act(1);
    app.unpair(a.fingerprint);
    app.forget(0);
    assert_eq!(app.entries().count(), 2);
    assert!(app.busy());
    assert!(!app.close());
    app.act(0);
    app.act(0);
    app.act(1);
    assert_eq!(app.connections.stops.get(), 1);
    assert_eq!(app.connections.starts.get(), 1);
    app.ended(Ok(Report {
        reason: None,
        summary: None,
        stream: StreamInfo {
            format: VideoFormat::HevcMain,
            width: 1920,
            height: 1080,
            fps: 60,
            display: DisplayId(1),
            bitrate: 1000,
        },
    }));
    assert!(!app.busy());
    assert!(app.store.load().unwrap().notes("first").stream.is_some());
    app.act(1);
    assert_eq!(app.connections.starts.get(), 2);
    app.ended(Err(anyhow::anyhow!("child failed")));
    assert!(!app.busy());
    let updates = app.take_updates();
    assert!(updates.show_window);
    assert!(updates.notice.unwrap().contains("failed"));
}

#[test]
fn stale_card_cannot_connect_or_delete_replacement_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.paired("first", Ok(peer("first", 1)));
    let replacement = peer("FIRST", 2);
    app.data
        .known_hosts()
        .unwrap()
        .add(replacement.clone())
        .unwrap();
    app.act(0);
    assert!(!app.busy());
    app.forget(0);
    assert_eq!(app.data.known_hosts().unwrap().list(), [replacement]);
}

#[test]
fn damaged_files_survive_migration_setup_and_automatic_saves() {
    let dir = tempfile::tempdir().unwrap();
    let data = data(&dir);
    data.known_hosts().unwrap().add(peer("first", 1)).unwrap();
    let launcher = dir.path().join("launcher.json");
    for path in [&data.settings_path(), &launcher] {
        fs::write(path, "broken").unwrap();
    }
    let mut app = launch(&dir, true);
    let notice = app.take_updates().notice.unwrap();
    assert!(notice.contains("settings.json"));
    assert!(notice.contains("Fix or delete"));
    assert!(notice.contains("launcher.json"));
    app.open();
    app.connect_on_open();
    assert!(app.take_updates().notice.is_none());
    app.open_screen_recording();
    assert!(!app.os.opened.get());
    app.choose_role(false);
    app.toggle_host(false);
    app.forget(0);
    for path in [&data.settings_path(), &launcher] {
        assert_eq!(fs::read_to_string(path).unwrap(), "broken");
    }
}

#[test]
fn settings_change_cancels_wait_for_presence_and_preserves_external_edits() {
    use deskstream_proto::PROTOCOL_VERSION;
    use deskstream_proto::control::{Os, Presence, Streaming};

    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.paired("first", Ok(peer("first", 1)));
    app.remembered.used("first", std::time::SystemTime::now());
    let mut external = app.data.settings().unwrap();
    external.host.port = 9000;
    external.general.on_open = OnOpen::ConnectLast;
    app.data.set_settings(&external).unwrap();
    app.open();
    app.connect_on_reopen();
    assert_eq!(app.connect_when_seen.as_deref(), Some("first"));
    app.take_updates();
    app.change("on-open", Change::Chosen(0));
    assert_eq!(app.data.settings().unwrap().host.port, 9000);
    assert!(app.take_updates().settings);
    assert!(!app.take_updates().settings);
    let presence = || {
        rows::Observation::Presence(Presence {
            protocol: PROTOCOL_VERSION,
            host_name: "PC".into(),
            streaming: Streaming::Nobody,
            displays: Vec::new(),
            os: Os::Windows,
            makes_displays: false,
            machine: None,
        })
    };
    let id = app.hosts[0].id;
    app.observe(id, presence());
    assert!(!app.busy());
    app.change("on-open", Change::Chosen(1));
    app.connect_on_open();
    assert!(app.busy());
    app.ended(Err(anyhow::anyhow!("ended")));
    app.forget(0);
    app.observe(id, presence());
    assert!(!app.busy());
    assert!(app.store.load().unwrap().last_address().is_none());
}

#[test]
fn outgoing_write_failure_never_grants_reverse_access_and_partial_success_is_visible() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    let known = dir.path().join("known_hosts.json");
    fs::write(&known, "broken").unwrap();
    app.paired("pc", Ok(peer("pc", 1)));
    assert!(
        app.take_updates()
            .pair_error
            .unwrap()
            .contains("known_hosts.json")
    );
    assert!(app.data.paired_clients().unwrap().list().is_empty());
    assert_eq!(app.entries().count(), 0);
    fs::remove_file(known).unwrap();

    let clients = dir.path().join("host").join("paired-clients.json");
    fs::create_dir_all(clients.parent().unwrap()).unwrap();
    fs::write(&clients, "broken").unwrap();
    app.paired("pc", Ok(peer("pc", 1)));
    assert!(app.take_updates().notice.unwrap().contains("connect back"));
    assert_eq!(fs::read_to_string(clients).unwrap(), "broken");
    assert_eq!(app.entries().count(), 1);
    assert_eq!(app.data.known_hosts().unwrap().list(), [peer("pc", 1)]);
}

#[test]
fn re_pairing_while_streaming_keeps_disconnect_available_on_the_new_card() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.paired("pc", Ok(peer("pc", 1)));
    app.act(0);
    app.host_changed(Some(event(&peer("new-address", 1))));
    assert_eq!(app.entries().count(), 1);
    assert_eq!(
        app.entries().next().unwrap().action(),
        Some(rows::Action::Disconnect)
    );
    app.act(0);
    assert_eq!(app.connections.stops.get(), 1);
    app.ended(Err(anyhow::anyhow!("ended")));
    assert_eq!(
        app.entries().next().unwrap().action(),
        Some(rows::Action::Connect)
    );
}

#[test]
fn setup_shows_start_failure_without_asking_to_enable_hosting() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.host.start_error = Some("Port in use".into());
    app.choose_role(true);
    assert_eq!(app.step(), SetupStep::Ready);
    assert_eq!(app.snapshot().state.status_card().2, "Port in use");
    assert!(app.take_updates().notice.is_none());
}

#[test]
fn unreadable_clients_do_not_freeze_the_pin_or_hide_host_errors() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.choose_role(true);
    assert!(app.snapshot().state.pairing_pin.is_some());
    app.done();
    let path = dir.path().join("host/paired-clients.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "broken").unwrap();
    app.toggle_host(false);
    assert!(!app.snapshot().state.running);
    assert!(app.snapshot().state.pairing_pin.is_none());
    assert_eq!(app.system().host_summary, "Off");
    assert!(
        app.take_updates()
            .notice
            .unwrap()
            .contains("paired-clients.json")
    );

    app.host.start_error = Some("Cannot load clients".into());
    app.toggle_host(true);
    assert!(app.snapshot().state.enabled);
    assert_eq!(app.snapshot().state.header_badge().0, "Host error");
    assert_eq!(app.snapshot().state.status_card().0, "PROBLEM");
    assert_eq!(app.system().host_summary, "Problem");
    assert_eq!(fs::read_to_string(path).unwrap(), "broken");
}

#[test]
fn unchanged_host_name_preserves_notices_and_does_not_retry_startup() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.host.start_error = Some("Port in use".into());
    app.toggle_host(true);
    app.take_updates();
    let syncs = app.host.syncs;
    app.host_rename("");
    let updates = app.take_updates();
    assert!(!updates.clear_notices);
    assert!(!updates.host);
    assert_eq!(app.host.syncs, syncs);
}

#[test]
fn removal_refreshes_host_once_with_or_without_device_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    for nickname in ["", "Office"] {
        app.paired("pc", Ok(peer("pc", 1)));
        app.open_device(0);
        app.rename(nickname);
        let before = app.host.snapshots.get();
        app.forget(0);
        assert_eq!(app.host.snapshots.get(), before + 1);
    }
}

#[test]
fn sign_in_shows_the_window_only_when_asked_and_never_connects() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.paired("first", Ok(peer("first", 1)));
    app.remembered.used("first", std::time::SystemTime::now());
    app.edit(|settings| settings.general.on_open = OnOpen::ConnectLast);
    app.take_updates();

    app.started(true);
    assert!(!app.take_updates().show_window);
    assert!(app.connect_when_seen.is_none());

    app.change("show-window-at-sign-in", Change::Toggled(true));
    app.started(true);
    assert!(app.take_updates().show_window);
    assert!(app.connect_when_seen.is_none());

    app.started(false);
    assert!(app.take_updates().show_window);
    assert_eq!(app.connect_when_seen.as_deref(), Some("first"));
}

#[test]
fn damaged_history_does_not_force_setup_to_open_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    data(&dir).settings().unwrap();
    fs::write(dir.path().join("launcher.json"), "broken").unwrap();
    let mut app = launch(&dir, true);
    assert_eq!(app.page(), Page::Setup);
    assert!(!app.show_on_start(true));
    let updates = app.take_updates();
    assert!(!updates.show_window);
    assert!(updates.notice.unwrap().contains("launcher.json"));
}

#[test]
fn standalone_permissions_refresh_after_restart_even_when_hosting_stays_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, true);
    app.choose_role(true);
    grant(&mut app);
    app.done();
    app.open_permissions();
    app.open_screen_recording();
    drop(app);

    let mut app = launch(&dir, true);
    app.open();
    assert!(app.poll_permissions());
    assert!(app.snapshot().state.permissions_missing);
    grant(&mut app);
    assert_eq!(app.page(), Page::Host);
    assert!(!app.poll_permissions());
    assert!(!app.snapshot().state.permissions_missing);
    assert!(!app.data.settings().unwrap().general.resume_mac_permissions);

    app.open_permissions();
    app.os.permissions.screen_recording = false;
    app.leave_permissions(false);
    assert_eq!(app.page(), Page::Host);
    assert!(app.snapshot().state.permissions_missing);
}

#[test]
fn only_visible_idle_cards_receive_round_trip_updates() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.paired("first", Ok(peer("first", 1)));
    let id = app.hosts[0].id;
    let sample = |app: &mut App| {
        app.take_updates();
        app.observe(
            id,
            crate::rows::Observation::RoundTrip(std::time::Duration::from_millis(2)),
        );
        let updates = app.take_updates();
        assert!(!updates.cards);
        updates.readings
    };
    app.close();
    assert!(!sample(&mut app));
    app.open();
    assert!(sample(&mut app));
    app.act(0);
    assert!(app.busy());
    assert!(!sample(&mut app));
}

fn report() -> Report {
    Report {
        reason: None,
        summary: None,
        stream: StreamInfo {
            format: VideoFormat::HevcMain,
            width: 1920,
            height: 1080,
            fps: 60,
            display: DisplayId(1),
            bitrate: 1000,
        },
    }
}

#[test]
fn automatic_checks_follow_the_setting_and_show_only_a_newer_release() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    assert_eq!(app.updater.checks.get(), 1, "checks at start");
    // One check at a time.
    app.check_for_updates(false);
    assert_eq!(app.updater.checks.get(), 1);
    app.checked(Err(anyhow::anyhow!("offline")));
    assert_eq!(
        app.update,
        Update::Unknown,
        "a failed daily check stays quiet"
    );
    assert!(!app.update_view().badge);
    app.check_for_updates(false);
    app.checked(Ok(Some(Version::new(9, 0, 0))));
    assert_eq!(app.update, Update::Available(Version::new(9, 0, 0)));
    let view = app.update_view();
    assert!(view.badge);
    assert_eq!(view.action, "Update");
    assert_eq!(
        app.release_notes().as_deref(),
        Some("https://github.com/zanotra/deskstream/releases/tag/v9.0.0")
    );

    app.change("check-for-updates", Change::Toggled(false));
    assert!(!app.data.settings().unwrap().general.check_for_updates);
    app.check_for_updates(false);
    assert_eq!(app.updater.checks.get(), 2);
    // Check now works with the schedule off, and turning it back on checks straight away.
    app.check_for_updates(true);
    assert_eq!(app.updater.checks.get(), 3);
    app.checked(Ok(None));
    assert_eq!(app.update_view().stage, UpdateStage::Latest);
    app.change("check-for-updates", Change::Toggled(true));
    assert_eq!(app.updater.checks.get(), 4);
}

#[test]
fn a_manual_check_shows_its_failure_and_tries_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    app.checked(Ok(None));
    app.check_for_updates(true);
    assert_eq!(app.update_view().stage, UpdateStage::Checking);
    app.checked(Err(anyhow::anyhow!("could not fetch the release")));
    let view = app.update_view();
    assert_eq!(view.stage, UpdateStage::Failed);
    assert_eq!(view.title, "Could not check for updates");
    assert_eq!(view.detail, "Could not fetch the release.");
    assert!(!view.badge);
    app.update_now();
    assert_eq!(app.update, Update::Checking);
    assert_eq!(app.updater.checks.get(), 3);
}

/// Offers `app` a newer version.
fn offered(app: &mut App) -> Version {
    let version = Version::new(9, 0, 0);
    app.checked(Ok(Some(version.clone())));
    version
}

const ENDS_SESSION: &str = "End and update";

#[test]
fn updating_downloads_installs_and_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    let version = offered(&mut app);
    app.update_now();
    assert_eq!(
        *app.updater.downloads.borrow(),
        std::slice::from_ref(&version)
    );
    app.downloading(5_000_000, Some(20_000_000));
    let view = app.update_view();
    assert_eq!(view.progress, Some(0.25));
    assert_eq!(view.detail, "5.0 MB of 20.0 MB");
    // A check while downloading leaves it alone.
    app.check_for_updates(true);
    app.checked(Ok(None));
    assert_eq!(app.update_view().stage, UpdateStage::Downloading);
    app.downloaded(Ok(()));
    assert_eq!(*app.updater.installs.borrow(), [false]);
    assert_eq!(app.update, Update::Installing(version.clone()));
    app.take_updates();
    app.installed(Ok(Install::Done));
    assert_eq!(app.updater.relaunches.get(), 1);
    assert!(app.take_updates().quit);
    assert_eq!(app.update, Update::Restarting(version));
}

#[test]
fn updating_during_sessions_ends_them_once_the_new_copy_is_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    let version = offered(&mut app);
    assert_eq!(app.update_view().action, "Update");
    app.paired("first", Ok(peer("first", 1)));
    app.act(0);
    let client = Fingerprint([2; 32]);
    app.host.active.set(Some(client));
    app.refresh_host();
    let view = app.update_view();
    assert_eq!(view.action, ENDS_SESSION);
    assert!(view.detail.contains("ends the session"), "{}", view.detail);

    app.update_now();
    app.downloaded(Ok(()));
    assert_eq!(
        *app.updater.installs.borrow(),
        [false],
        "the service's session is asked about on its own"
    );
    assert_eq!(app.connections.stops.get(), 0, "runs until it is installed");
    assert!(app.host.active.get().is_some());
    app.installed(Ok(Install::Done));
    assert_eq!(app.connections.stops.get(), 1);
    assert!(app.host.active.get().is_none());
    assert_eq!(app.update, Update::Ending(version.clone()));

    // The client connects again before the session started here has ended.
    app.host.active.set(Some(client));
    app.refresh_host();
    assert!(app.host.active.get().is_none(), "ended again");
    app.refresh_host();
    assert_eq!(app.updater.relaunches.get(), 0);
    app.take_updates();
    app.ended(Ok(report()));
    assert_eq!(app.updater.relaunches.get(), 1);
    assert!(app.take_updates().quit);
    assert_eq!(app.update, Update::Restarting(version));
}

#[test]
fn a_failed_update_leaves_the_session_running() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    offered(&mut app);
    app.paired("first", Ok(peer("first", 1)));
    app.act(0);
    app.update_now();
    app.downloaded(Err(anyhow::anyhow!("offline")));
    let view = app.update_view();
    assert_eq!(view.action, ENDS_SESSION);
    assert_eq!(view.detail, "Offline. Updating ends the session.");
    app.update_now();
    app.downloaded(Ok(()));
    app.installed(Err(anyhow::anyhow!("could not rename")));
    assert!(app.busy());
    assert_eq!(app.connections.stops.get(), 0);
}

#[test]
fn a_session_started_after_asking_to_update_holds_it_until_asked_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    let version = offered(&mut app);
    app.paired("first", Ok(peer("first", 1)));
    app.act(0);
    app.update_now();
    // During the download, before anything changed on disk, and with the same device.
    app.ended(Ok(report()));
    app.act(0);
    app.downloaded(Ok(()));
    assert_eq!(app.update, Update::Ready(version.clone()));
    assert!(app.updater.installs.borrow().is_empty());
    assert_eq!(app.update_view().action, ENDS_SESSION);
    app.ended(Ok(report()));
    assert_eq!(app.update_view().action, "Restart");
    app.update_now();
    // During the install, which leaves only the restart.
    app.act(0);
    app.installed(Ok(Install::Done));
    assert_eq!(app.update, Update::Installed(version.clone()));
    assert_eq!(app.connections.stops.get(), 0);
    // Allowed to end that one, a client that connects as it ends is another.
    app.update_now();
    app.host.active.set(Some(Fingerprint([2; 32])));
    app.refresh_host();
    assert_eq!(app.update, Update::Installed(version.clone()));
    assert!(app.host.active.get().is_some());
    app.host.active.set(None);
    app.refresh_host();
    app.update_now();
    assert_eq!(app.connections.stops.get(), 1);
    assert_eq!(app.update, Update::Ending(version.clone()));
    app.ended(Ok(report()));
    assert_eq!(app.updater.relaunches.get(), 1);
    assert_eq!(app.update, Update::Restarting(version));
}

#[test]
fn a_session_of_the_windows_service_is_ended_only_after_asking() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    let version = offered(&mut app);
    app.update_now();
    app.downloaded(Ok(()));
    app.installed(Ok(Install::ServiceSession));
    assert_eq!(app.update, Update::Ready(version.clone()));
    assert_eq!(app.update_view().action, ENDS_SESSION);
    app.update_now();
    assert_eq!(*app.updater.installs.borrow(), [false, true]);
    app.installed(Ok(Install::Done));
    assert_eq!(app.update, Update::Restarting(version));
}

#[test]
fn an_update_that_cannot_restart_stays_installed_for_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    let version = Version::new(9, 0, 0);
    app.checked(Ok(Some(version.clone())));
    app.update_now();
    app.downloaded(Ok(()));
    app.updater.cannot_relaunch.set(true);
    app.take_updates();
    app.installed(Ok(Install::Done));
    assert!(!app.take_updates().quit);
    assert_eq!(app.update_view().stage, UpdateStage::Installed);
    app.check_for_updates(true);
    assert_eq!(app.update, Update::Installed(version.clone()));
    // Restart tries again.
    app.updater.cannot_relaunch.set(false);
    app.update_now();
    assert!(app.take_updates().quit);
    assert_eq!(app.update, Update::Restarting(version));
}

#[test]
fn a_failed_download_or_install_offers_the_same_version_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = launch(&dir, false);
    let version = Version::new(9, 0, 0);
    app.checked(Ok(Some(version.clone())));
    app.update_now();
    app.downloaded(Err(anyhow::anyhow!("the download does not match")));
    let view = app.update_view();
    assert_eq!(view.title, "Could not update to 9.0.0");
    assert_eq!(view.detail, "The download does not match.");
    assert!(view.badge);
    app.update_now();
    app.downloaded(Ok(()));
    app.installed(Err(anyhow::anyhow!("could not rename")));
    assert_eq!(app.update_view().stage, UpdateStage::Failed);
    app.update_now();
    assert_eq!(app.updater.downloads.borrow().len(), 3);
}
