//! Desktop state and transitions. The window supplies navigation events and applies one
//! batch of changes per callback, including callbacks from the host and child processes.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Instant;

use anyhow::Result;
use deskstream_client::data::Data;
use deskstream_client::settings::{self, Close, DeviceList, OnOpen, Settings};
use deskstream_host::engine::MacPermissions;
use deskstream_net::identity::Fingerprint;
use deskstream_net::store::{KnownHost, PairedClient};
use deskstream_net::{PAIRING_WINDOW, PairedPeer, Pin};

use crate::host_ui::HostViewState;
use crate::pages::{self, Change, Outcome, Section, Target};
use crate::rows::{self, HostEntry};
use crate::state::{Remembered, Store};
use crate::ui::{Page, SetupStep};

mod devices;
#[cfg(test)]
mod tests;
mod updates;

pub use updates::{Install, Update, view as update_view};

pub trait HostControl {
    fn sync(&mut self, settings: &Settings);
    fn snapshot(&self, settings: &Settings) -> HostSnapshot;
    fn open_pairing(&self) -> bool;
    fn cancel_pairing(&self);
    fn disconnect(&self);
    fn set_clipboard(&self, fingerprint: Fingerprint, share: bool) -> Result<()>;
    fn add_paired(&self, peer: &KnownHost) -> Result<()>;
    fn unpair(&self, fingerprint: Fingerprint) -> Result<()>;
}

pub struct HostSnapshot {
    pub state: HostViewState,
    pub clients: Result<Vec<PairedClient>>,
    pub active: Option<Fingerprint>,
    /// Where each paired device last connected to this one from.
    pub addresses: HashMap<Fingerprint, IpAddr>,
}

impl Default for HostSnapshot {
    fn default() -> Self {
        Self {
            state: HostViewState::default(),
            clients: Ok(Vec::new()),
            active: None,
            addresses: HashMap::new(),
        }
    }
}

impl HostSnapshot {
    /// Show no rows when the offline store is unreadable. The core reports the error
    /// and defers pending pairings until it can check for revocations.
    pub fn clients(&self) -> &[PairedClient] {
        self.clients.as_deref().unwrap_or_default()
    }
}

pub trait Connections {
    /// Dropping the guard cancels the watch. Observations already in flight carry its id.
    type Watch;
    fn watch(&self, id: u64, host: KnownHost) -> Self::Watch;
    /// Where else to look for the device while it does not answer at its own address.
    fn look_elsewhere(&self, watch: &Self::Watch, address: Option<String>);
    fn pair(&self, address: String, host: settings::Host, pin: Pin);
    fn start(&self, address: &str) -> Result<Box<dyn FnOnce()>>;
}

/// Finding and installing a newer release, each in the background.
pub trait Updater {
    /// Asks for the latest release, answered through `Launcher::checked`.
    fn check(&self);
    /// Downloads and checks `version` beside this copy, reporting through `Launcher::downloading`
    /// and answered through `Launcher::downloaded`.
    fn download(&self, version: &deskstream_update::Version);
    /// Puts the downloaded copy in this one's place, answered through `Launcher::installed`.
    /// Without `ends_service_session` it leaves a session of the Windows service alone.
    fn install(&self, ends_service_session: bool);
    /// Starts the installed copy, for this one to quit.
    fn relaunch(&self) -> Result<()>;
}

pub trait System {
    fn is_mac(&self) -> bool;
    fn permissions(&self) -> MacPermissions;
    fn open_screen_recording(&self);
    fn open_accessibility(&self);
    fn starts_at_sign_in(&self) -> bool;
    fn start_at_sign_in(&self, enabled: bool) -> Result<()>;
    fn sound_devices(&self) -> Result<(DeviceList, DeviceList)>;
}

#[derive(Default)]
pub struct Updates {
    pub cards: bool,
    pub readings: bool,
    pub settings: bool,
    pub host: bool,
    pub clear_notices: bool,
    pub show_window: bool,
    pub notice: Option<String>,
    pub selected: Option<i32>,
    pub pair_address: Option<String>,
    pub pair_error: Option<String>,
    /// The updated copy has started, so this one quits.
    pub quit: bool,
}

struct Watched<W> {
    id: u64,
    entry: HostEntry,
    guard: W,
}

struct Session {
    id: u64,
    peer: KnownHost,
    name: String,
    // None after asking to disconnect, until the child exits.
    disconnect: Option<Box<dyn FnOnce()>>,
}

pub struct Launcher<H, C: Connections, O, U> {
    data: Data,
    host: H,
    connections: C,
    os: O,
    updater: U,
    store: Store,
    remembered: Remembered,
    settings: Settings,
    system: pages::System,
    section: Section,
    device: Option<Fingerprint>,
    typed: Option<(String, String)>,
    hosts: Vec<Watched<C::Watch>>,
    next_id: u64,
    connect_when_seen: Option<String>,
    session: Option<Session>,
    pairing: bool,
    pending: Vec<KnownHost>,
    snapshot: HostSnapshot,
    pin_expires: Option<Instant>,
    permissions: MacPermissions,
    page: Page,
    host_return_page: Page,
    step: SetupStep,
    first_run: bool,
    visible: bool,
    update: Update,
    /// The sessions that ran when the update was asked for, which it may end.
    update_ends: updates::Sessions,
    /// The last install found the Windows service hosting a session.
    service_session: bool,
    /// A check is on its way, whether from the window or the schedule.
    checking: bool,
    updates: Updates,
}

impl<H: HostControl, C: Connections, O: System, U: Updater> Launcher<H, C, O, U> {
    pub fn new(
        data: Data,
        settings: Result<Settings>,
        host: H,
        connections: C,
        os: O,
        updater: U,
    ) -> Result<Self> {
        let known = data.known_hosts()?;
        let store = Store::new(data.dir());
        let valid_settings = settings.is_ok();
        let mut errors = Vec::new();
        let settings = settings.unwrap_or_else(|error| {
            errors.push(format!(
                "{error:#}. Fix or delete the file before starting a session."
            ));
            Settings::default()
        });
        let remembered = store.load().unwrap_or_else(|error| {
            errors.push(format!("{error:#}"));
            Remembered::default()
        });
        let system = pages::System {
            start_at_sign_in: os.starts_at_sign_in(),
            mac_keep_displays: os.is_mac(),
            ..Default::default()
        };
        let mut app = Self {
            data,
            host,
            connections,
            os,
            updater,
            store,
            remembered,
            settings,
            system,
            section: Section::General,
            device: None,
            typed: None,
            hosts: Vec::new(),
            next_id: 0,
            connect_when_seen: None,
            session: None,
            pairing: false,
            pending: Vec::new(),
            snapshot: HostSnapshot::default(),
            pin_expires: None,
            permissions: MacPermissions::default(),
            page: Page::Hosts,
            host_return_page: Page::Hosts,
            step: SetupStep::Role,
            first_run: false,
            visible: false,
            update: Update::Unknown,
            update_ends: updates::Sessions::default(),
            service_session: false,
            checking: false,
            updates: Updates::default(),
        };
        if app.system.start_at_sign_in {
            // Keep the entry pointing here after the launcher moves.
            app.start_at_sign_in(true);
        }
        for peer in known.list() {
            app.watch(peer.clone());
        }
        if valid_settings {
            app.startup();
        }
        app.host.sync(&app.settings);
        app.refresh_host();
        app.check_for_updates(false);
        app.updates.settings = true;
        app.updates.cards = true;
        if !errors.is_empty() {
            app.tell(rows::capitalized(&errors.join("\n")));
        }
        Ok(app)
    }

    fn startup(&mut self) {
        self.first_run = !self.settings.general.setup_completed;
        if self.os.is_mac() && self.settings.general.resume_mac_permissions {
            // A restart has no previous Settings stack. Host's Back goes directly home.
            self.host_return_page = Page::Hosts;
            self.page = Page::Setup;
            self.step = SetupStep::Permissions;
        } else if self.first_run {
            let mut settings = self.settings.clone();
            let incoming = self
                .data
                .paired_clients()
                .is_ok_and(|clients| !clients.list().is_empty());
            if settings.adopt_existing_host(incoming)
                || settings.host.enabled
                || !self.hosts.is_empty()
            {
                settings.general.setup_completed = true;
                match self.data.set_settings(&settings) {
                    Ok(()) => {
                        self.settings = settings;
                        self.first_run = false;
                    }
                    Err(error) => self.failed(error),
                }
            } else {
                self.page = Page::Setup;
            }
        }
    }

    pub fn take_updates(&mut self) -> Updates {
        std::mem::take(&mut self.updates)
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }
    pub fn settings_path(&self) -> std::path::PathBuf {
        self.data.settings_path()
    }
    pub fn system(&self) -> &pages::System {
        &self.system
    }
    pub fn section(&self) -> Section {
        self.section
    }
    pub fn device(&self) -> Option<Fingerprint> {
        self.device
    }
    pub fn snapshot(&self) -> &HostSnapshot {
        &self.snapshot
    }
    pub fn permissions(&self) -> MacPermissions {
        self.permissions
    }
    pub fn page(&self) -> Page {
        self.page
    }
    pub fn host_return_page(&self) -> Page {
        self.host_return_page
    }
    pub fn step(&self) -> SetupStep {
        self.step
    }
    pub fn first_run(&self) -> bool {
        self.first_run
    }
    pub fn pairing(&self) -> bool {
        self.pairing
    }
    pub fn busy(&self) -> bool {
        self.session.is_some()
    }
    /// Opens the window and connects as the settings ask when the app starts, `background` when the
    /// OS started it at sign-in. A session takes the keyboard, so sign-in never starts one.
    pub fn started(&mut self, background: bool) {
        if self.show_on_start(background) {
            self.open();
        }
        if !background {
            self.connect_on_open();
        }
    }

    fn show_on_start(&self, background: bool) -> bool {
        !background
            || self.settings.general.show_window_at_sign_in
            || (self.page == Page::Setup && self.step == SetupStep::Permissions)
    }

    pub fn poll_permissions(&self) -> bool {
        self.visible && self.page == Page::Setup && self.step == SetupStep::Permissions
    }

    // The view handles Back and opening the empty Pair form locally.
    pub fn navigated(&mut self, page: Page) {
        self.page = page;
    }

    pub fn open(&mut self) {
        self.visible = true;
        self.updates.show_window = true;
        self.updates.readings = true;
        self.refresh_host();
    }

    pub fn close(&mut self) -> bool {
        self.visible = false;
        self.settings.general.close == Close::Quit && !self.busy() && !self.settings.host.enabled
    }

    pub fn open_settings(&mut self) {
        self.page = Page::Settings;
        self.system.start_at_sign_in = self.os.starts_at_sign_in();
        self.reload();
    }

    pub fn open_section(&mut self, section: Section) {
        if section == Section::Host {
            self.open_host(Page::Settings);
            return;
        }
        self.section = section;
        if section == Section::Sound {
            match self.os.sound_devices() {
                Ok((speakers, microphones)) => {
                    self.system.speakers = speakers;
                    self.system.microphones = microphones;
                }
                Err(error) => tracing::warn!("could not list sound devices: {error:#}"),
            }
        }
        self.page = Page::Section;
        self.reload();
    }

    pub fn open_host(&mut self, return_to: Page) {
        self.host_return_page = return_to;
        self.page = Page::Host;
        if self.reload() {
            self.host.sync(&self.settings);
        }
        self.refresh_host();
    }

    pub fn header_clicked(&mut self) {
        self.open_host(Page::Hosts);
        if self.snapshot.state.permissions_missing {
            self.open_permissions();
        }
    }

    pub fn open_permissions(&mut self) {
        self.first_run = false;
        self.ask_permissions();
    }

    fn ask_permissions(&mut self) {
        self.step = SetupStep::Permissions;
        self.page = Page::Setup;
        self.permissions = self.os.permissions();
    }

    pub fn choose_role(&mut self, share: bool) {
        if !share {
            self.finish_setup(false);
        } else if self.os.is_mac() && !self.os.permissions().all_required() {
            self.ask_permissions();
        } else {
            self.ready();
        }
    }

    pub fn open_screen_recording(&mut self) {
        // macOS can quit and reopen the app immediately after granting Screen Recording.
        if self.edit(|settings| settings.general.resume_mac_permissions = true) {
            self.os.open_screen_recording();
            self.permissions = self.os.permissions();
        }
    }

    pub fn open_accessibility(&mut self) {
        self.os.open_accessibility();
        self.permissions = self.os.permissions();
    }

    pub fn continue_permissions(&mut self) {
        self.permissions = self.os.permissions();
        if !self.permissions.all_required() {
            return;
        }
        if self.first_run {
            self.ready();
        } else if self.settings.host.enabled {
            self.leave_permissions(false);
        } else {
            self.toggle_host(true);
        }
    }

    pub fn leave_permissions(&mut self, skip: bool) {
        if self.first_run && skip {
            self.finish_setup(false);
        } else if self.edit(|settings| settings.general.resume_mac_permissions = false) {
            if self.first_run {
                self.step = SetupStep::Role;
            } else {
                // Grants can change between the last poll and leaving the checklist.
                self.refresh_host();
                self.page = Page::Host;
            }
        }
    }

    fn ready(&mut self) {
        if self.edit(|settings| {
            settings.host.enabled = true;
            settings.general.resume_mac_permissions = false;
        }) {
            self.step = SetupStep::Ready;
            self.page = Page::Setup;
            // Ready already shows the startup error when the host could not bind.
            if self.snapshot.state.running {
                self.host_pair();
            }
        }
    }

    pub fn done(&mut self) {
        self.finish_setup(true);
    }

    fn finish_setup(&mut self, host: bool) {
        if self.configure_host(host) {
            self.first_run = false;
            self.page = Page::Hosts;
        }
    }

    fn configure_host(&mut self, enabled: bool) -> bool {
        self.edit(|settings| {
            settings.host.enabled = enabled;
            settings.general.setup_completed = true;
            settings.general.resume_mac_permissions = false;
        })
    }

    pub fn toggle_host(&mut self, on: bool) {
        if on && self.os.is_mac() && !self.os.permissions().all_required() {
            self.open_permissions();
        } else if self.configure_host(on) {
            self.page = Page::Host;
        }
    }

    pub fn host_pair(&mut self) {
        if !self.host.open_pairing() {
            self.tell("Turn hosting on before pairing a device.".into());
            return;
        }
        self.pin_expires = None;
        self.refresh_host();
    }

    pub fn cancel_pairing(&mut self) {
        self.host.cancel_pairing();
        self.refresh_host();
    }

    pub fn disconnect_client(&self) {
        self.host.disconnect();
    }

    pub fn clipboard(&mut self, fingerprint: Fingerprint, share: bool) {
        if let Err(error) = self.host.set_clipboard(fingerprint, share) {
            self.failed(error);
        }
        self.refresh_host();
    }

    pub fn host_changed(&mut self, paired: Option<PairedPeer>) {
        if let Some(peer) = paired
            && let Some(address) = peer.host_address
        {
            self.pending.retain(|old| {
                old.fingerprint != peer.fingerprint && !old.address.eq_ignore_ascii_case(&address)
            });
            self.pending.push(KnownHost {
                name: peer.name,
                fingerprint: peer.fingerprint,
                address,
            });
        }
        self.refresh_host();
    }

    pub fn refresh_host(&mut self) {
        self.permissions = self.os.permissions();
        self.updates.host = true;
        let mut snapshot = self.host.snapshot(&self.settings);
        let state = &mut snapshot.state;
        state.permissions_missing =
            state.enabled && self.os.is_mac() && !self.permissions.all_required();
        // A PIN can also be opened or replaced from the CLI.
        if state.pairing_pin.is_none() || state.pairing_pin != self.snapshot.state.pairing_pin {
            self.pin_expires = None;
        }
        if state.pairing_pin.is_some() {
            let now = Instant::now();
            let expires = self.pin_expires.get_or_insert(now + PAIRING_WINDOW);
            state.pairing_remaining_secs = Some(expires.saturating_duration_since(now).as_secs());
        }
        self.system.host_summary = state.settings_summary();
        self.snapshot = snapshot;
        match &self.snapshot.clients {
            Ok(_) => self.retry_pairings(),
            Err(error) => {
                tracing::warn!("{error:#}");
                self.tell(rows::capitalized(&format!("{error:#}")));
            }
        }
        self.look_elsewhere();
        self.sessions_changed();
    }

    pub fn retell(&mut self) {
        self.updates.readings = true;
        if !self.pending.is_empty() {
            self.refresh_host();
        }
    }

    fn reload(&mut self) -> bool {
        self.updates.settings = true;
        match self.data.settings() {
            Ok(settings) => {
                self.apply_settings(settings);
                true
            }
            Err(error) => {
                self.failed(error);
                false
            }
        }
    }

    fn apply_settings(&mut self, settings: Settings) {
        if self.settings == settings {
            return;
        }
        self.settings = settings;
        for watched in &mut self.hosts {
            own_settings(&mut watched.entry, &self.settings);
        }
        if self.settings.general.on_open != OnOpen::ConnectLast {
            self.connect_when_seen = None;
        }
        self.updates.cards = true;
    }

    fn edit(&mut self, change: impl FnOnce(&mut Settings)) -> bool {
        if !self.reload() {
            return false;
        }
        let mut settings = self.settings.clone();
        change(&mut settings);
        self.save_settings(settings)
    }

    fn save_settings(&mut self, settings: Settings) -> bool {
        if settings == self.settings {
            return true;
        }
        if let Err(error) = self.data.set_settings(&settings) {
            self.failed(error);
            return false;
        }
        let host_changed = self.settings.host != settings.host;
        self.apply_settings(settings);
        self.updates.clear_notices = true;
        if host_changed {
            self.host.sync(&self.settings);
            self.refresh_host();
        }
        true
    }

    pub fn typed(&mut self, id: String, text: String) {
        self.typed = Some((id, text));
    }

    pub fn left_page(&mut self) {
        if let Some((id, text)) = self.typed.take() {
            self.change(&id, Change::Entered(text));
        }
    }

    pub fn change(&mut self, id: &str, change: Change) {
        self.typed = None;
        if !self.reload() {
            return;
        }
        // A field committed on leaving a page still belongs to its original device.
        let target = if pages::is_device_row(id) {
            let Some(fp) = self.device else { return };
            Target::Device(fp)
        } else {
            Target::Every
        };
        let mut settings = self.settings.clone();
        match pages::apply(&mut settings, &self.system, target, id, change) {
            Ok(Outcome::Changed) => {
                let checks = self.settings.general.check_for_updates;
                if self.save_settings(settings) && !checks {
                    self.check_for_updates(false);
                }
            }
            Ok(Outcome::StartAtSignIn(enabled)) => self.start_at_sign_in(enabled),
            Ok(Outcome::Unchanged) => {}
            Err(reason) => self.tell(reason),
        }
    }

    pub fn rename(&mut self, nickname: &str) {
        if let Some(fp) = self.device {
            self.edit(|settings| {
                pages::rename(settings, fp, nickname);
            });
        }
    }

    pub fn host_rename(&mut self, name: &str) {
        self.edit(|settings| {
            pages::host_rename(settings, name);
        });
    }

    fn start_at_sign_in(&mut self, enabled: bool) {
        if let Err(error) = self.os.start_at_sign_in(enabled) {
            self.failed(error);
        }
        self.system.start_at_sign_in = self.os.starts_at_sign_in();
    }

    pub fn failed(&mut self, error: anyhow::Error) {
        tracing::warn!("{error:#}");
        self.tell(rows::capitalized(&format!("{error:#}")));
    }

    // The session may have been started from the tray with the window hidden.
    fn session_failure(&mut self, text: String) {
        self.page = Page::Hosts;
        self.visible = true;
        self.updates.show_window = true;
        self.tell(text);
    }

    fn tell(&mut self, text: String) {
        if let Some(notice) = &mut self.updates.notice
            && !notice.is_empty()
        {
            notice.push('\n');
            notice.push_str(&text);
        } else {
            self.updates.notice = Some(text);
        }
    }
}

fn own_settings(entry: &mut HostEntry, settings: &Settings) {
    let fingerprint = entry.known.fingerprint;
    entry.nickname = settings.device(fingerprint).nickname;
    entry.overrides = pages::overrides(settings, fingerprint);
}
