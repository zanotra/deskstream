//! The launcher on Windows and macOS: the tray or menu bar icon, the window, a watch on each
//! paired device, the settings pages and the sessions it starts.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use deskstream_client::data::Data;
use deskstream_client::settings::{DeviceList, Host, Settings, Theme};
use deskstream_host::engine::{self, MacPermissions};
use deskstream_launcher::core::{self, Connections, System};

use deskstream_launcher::pages::{self, Change, Section};
use deskstream_launcher::rows::Action;
use deskstream_launcher::ui::{
    CursorKind, InputEvent, LauncherView, Page, TrayHost, UiAction, ViewState,
};
use deskstream_launcher::watch::{Signals, WatchMode, watch};
use deskstream_launcher::{DEFAULT_HEIGHT, DEFAULT_WIDTH};
use deskstream_net::Pin;
use deskstream_net::identity::{Fingerprint, Identity};
use deskstream_net::presence::PresenceEndpoint;
use deskstream_net::store::KnownHost;
use tokio::sync::watch;

use crate::host_control::HostController;
use crate::network;
use crate::platform::{self, PlatformControl, PlatformEvent, PlatformProxy, TimerKind, TrayState};
use crate::session;
use crate::system::{self, Instance};

mod updater;

use updater::Releases;

/// How often "Last seen" and "Last used" catch up while nothing else changes.
const RETELL: Duration = Duration::from_secs(30);
/// How often macOS permission status polls while the Permissions checklist is open.
const PERMS_POLL: Duration = Duration::from_millis(750);
/// How often to look for a newer release while the setting is on, besides at start.
const UPDATE_CHECK: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a copy started by an update waits for the one it replaces to quit.
const UPDATE_HANDOVER: Duration = Duration::from_secs(30);

/// Options for the desktop app window and tray.
pub struct Options {
    /// Wait in the tray or menu bar instead of opening the window, as at sign-in.
    pub background: bool,
    /// Where to keep this computer's client identity, paired devices and settings, instead of the
    /// per-user default.
    pub data_dir: Option<PathBuf>,
    /// The process of the copy this one updated, which must quit before this one starts.
    pub updated_from: Option<u32>,
}

pub fn run(mut options: Options) -> Result<()> {
    // Absolute, so the sign-in entry finds the same place from any working directory.
    options.data_dir = options
        .data_dir
        .map(std::path::absolute)
        .transpose()
        .context("could not resolve the data directory")?;
    let data = Data::open(options.data_dir.clone())?;
    let handed_over = options
        .updated_from
        .map(|pid| (pid, deskstream_update::wait_for_exit(pid, UPDATE_HANDOVER)));
    let Some(instance) = Instance::claim(data.dir())? else {
        return Ok(());
    };
    log_to(&data)?;
    tracing::info!(
        "DeskStream {} keeps its data in {}",
        env!("CARGO_PKG_VERSION"),
        data.dir().display()
    );
    if let Some((pid, false)) = handed_over {
        tracing::warn!("the copy this one updated (process {pid}) had not quit");
    }
    deskstream_update::cleanup();
    if let Err(error) = system::carry_over_sign_in(options.data_dir.as_deref()) {
        tracing::warn!("{error:#}");
    }
    // Read before the launcher writes its own file, from which it carries a setting over.
    let settings = data.settings();
    let theme = settings
        .as_ref()
        .map_or(Theme::System, |settings| settings.general.theme);
    let (sender, receiver) = mpsc::channel();
    let post = Post {
        sender,
        proxy: platform::proxy(),
    };
    let mut app = App::new(data, options.data_dir, settings, post.clone(), receiver)?;
    instance.listen(move || {
        post.send(|core| {
            core.open();
            core.connect_on_reopen();
        })
    })?;
    if app.core.show_on_start(options.background) {
        app.core.open();
        app.core.connect_on_open();
    }
    platform::run(theme == Theme::Light, move |event, shell| {
        app.event(event, shell)
    })
}
fn log_to(data: &Data) -> Result<()> {
    std::fs::create_dir_all(data.dir())
        .with_context(|| format!("could not create {}", data.dir().display()))?;
    let path = data.dir().join("launcher.log");
    let file = std::fs::File::create(&path)
        .with_context(|| format!("could not create {}", path.display()))?;
    use tracing_subscriber::util::SubscriberInitExt;

    let filter = crate::log_filter(std::env::var("RUST_LOG").ok().as_deref());
    crate::log_subscriber(filter, Mutex::new(file), false).init();
    Ok(())
}

type Core = core::Launcher<HostController, Network, Desktop, Releases>;
type Work = Box<dyn FnOnce(&mut Core) + Send>;

#[derive(Clone)]
struct Post {
    sender: mpsc::Sender<Work>,
    proxy: PlatformProxy,
}
impl Post {
    fn send(&self, work: impl FnOnce(&mut Core) + Send + 'static) {
        // The receiver closes when the event loop exits.
        if self.sender.send(Box::new(work)).is_ok() {
            self.proxy.wake();
        }
    }
}
struct Desktop(Option<PathBuf>);

impl System for Desktop {
    fn is_mac(&self) -> bool {
        cfg!(target_os = "macos")
    }
    fn permissions(&self) -> MacPermissions {
        engine::mac_permissions()
    }
    fn open_screen_recording(&self) {
        engine::open_screen_recording_settings();
    }
    fn open_accessibility(&self) {
        engine::open_accessibility_settings();
    }
    fn starts_at_sign_in(&self) -> bool {
        system::starts_at_sign_in()
    }
    fn start_at_sign_in(&self, enabled: bool) -> Result<()> {
        system::start_at_sign_in(enabled, self.0.as_deref())
    }
    fn sound_devices(&self) -> Result<(DeviceList, DeviceList)> {
        deskstream_client::sound_devices()
    }
}

struct Network {
    post: Post,
    endpoint: Arc<PresenceEndpoint>,
    mode: watch::Receiver<WatchMode>,
    /// Tells when this computer's addresses change. Held here so the watches go on without the
    /// news if following the addresses fails.
    changed: Arc<watch::Sender<()>>,
    runtime: tokio::runtime::Handle,
    identity: Arc<Identity>,
    data_dir: Option<PathBuf>,
}

struct Watch {
    task: tokio::task::JoinHandle<()>,
    elsewhere: watch::Sender<Option<String>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Connections for Network {
    type Watch = Watch;

    fn watch(&self, id: u64, host: KnownHost) -> Watch {
        let post = self.post.clone();
        let (elsewhere, seen_at) = watch::channel(None);
        let signals = Signals {
            mode: self.mode.clone(),
            network: self.changed.subscribe(),
            elsewhere: seen_at,
        };
        let task = self.runtime.spawn(watch(
            Arc::clone(&self.endpoint),
            Arc::clone(&self.identity),
            host,
            signals,
            move |observation| {
                post.send(move |core| core.observe(id, observation));
            },
        ));
        Watch { task, elsewhere }
    }

    fn look_elsewhere(&self, watch: &Watch, address: Option<String>) {
        watch.elsewhere.send_if_modified(|current| {
            let changed = *current != address;
            *current = address;
            changed
        });
    }

    fn pair(&self, address: String, host: Host, pin: Pin) {
        let identity = Arc::clone(&self.identity);
        let post = self.post.clone();
        self.runtime.spawn(async move {
            let paired = deskstream_client::pair_device(&identity, &address, &host, &pin).await;
            post.send(move |core| core.paired(&address, paired));
        });
    }

    fn start(&self, address: &str) -> Result<Box<dyn FnOnce()>> {
        let post = self.post.clone();
        let (running, disconnect) = session::start(self.data_dir.as_deref(), address)?;
        std::thread::Builder::new()
            .name("deskstream-session".into())
            .spawn(move || {
                let ended = running.wait();
                post.send(move |core| core.ended(ended));
            })
            .context("could not start the session's thread")?;
        Ok(Box::new(move || disconnect.send()))
    }
}

struct App {
    core: Core,
    // Drop the host and watches while their runtime is still live.
    _runtime: tokio::runtime::Runtime,
    receiver: mpsc::Receiver<Work>,
    mode: watch::Sender<WatchMode>,
    window: Option<LauncherView>,
    tray: Option<TrayState>,
    keys: Vec<Fingerprint>,
    size: (u32, u32, f32),
    selected: i32,
    address: String,
    notice: Option<String>,
    minimized: bool,
    occluded: bool,
    system_light: bool,
    reduced: bool,
    cursor: CursorKind,
    timers: std::collections::HashSet<TimerKind>,
}
impl App {
    fn new(
        data: Data,
        data_dir: Option<PathBuf>,
        settings: Result<Settings>,
        post: Post,
        receiver: mpsc::Receiver<Work>,
    ) -> Result<Self> {
        let identity = Arc::new(data.identity()?);
        let runtime = engine::launcher_runtime()?;
        let (mode, rx) = watch::channel(WatchMode::Hidden);
        let endpoint = Arc::new(PresenceEndpoint::collecting(data.tokens()));
        let changed = Arc::new(watch::Sender::new(()));
        runtime.spawn({
            let (endpoint, changed) = (Arc::clone(&endpoint), Arc::clone(&changed));
            let post = post.clone();
            network::follow(move || {
                // Before the watches look again, so they do on the new sockets.
                endpoint.renew();
                changed.send_replace(());
                // The Host page shows one of them.
                post.send(|core| core.refresh_host());
            })
        });
        let network = Network {
            post: post.clone(),
            endpoint,
            mode: rx,
            changed,
            runtime: runtime.handle().clone(),
            identity,
            data_dir: data_dir.clone(),
        };
        let updater = Releases::new(post.clone(), data_dir.clone());
        let host = HostController::new(data_dir.clone(), runtime.handle().clone(), move |paired| {
            post.send(move |core| core.host_changed(paired))
        });
        let core = Core::new(data, settings, host, network, Desktop(data_dir), updater)?;
        Ok(Self {
            core,
            _runtime: runtime,
            receiver,
            mode,
            window: None,
            tray: None,
            keys: Vec::new(),
            size: (0, 0, 1.),
            selected: -1,
            address: String::new(),
            notice: None,
            minimized: false,
            occluded: false,
            system_light: false,
            reduced: false,
            cursor: CursorKind::Default,
            timers: Default::default(),
        })
    }

    fn event(&mut self, event: PlatformEvent, shell: &mut dyn PlatformControl) {
        use PlatformEvent::*;
        match event {
            Wake => {
                while let Ok(work) = self.receiver.try_recv() {
                    work(&mut self.core);
                }
            }
            TrayOpen => self.core.open(),
            TrayOpenHost | TrayPairHost => {
                self.core.open();
                self.core.open_host(Page::Hosts);
                if matches!(event, TrayPairHost) {
                    self.core.host_pair();
                }
            }
            TrayAct(i) => self.core.act(i),
            TrayQuit => {
                if !self.core.busy() {
                    shell.quit();
                }
                return;
            }
            WindowCloseRequested => self.close(shell),
            WindowResized {
                width_px,
                height_px,
                scale,
            } => {
                self.size = (width_px, height_px, scale);
                shell.request_redraw();
                return;
            }
            WindowMinimized(value) => self.minimized = value,
            WindowOccluded(value) => self.occluded = value,
            SystemThemeChanged(light) => self.system_light = light,
            WindowFocused(value) => {
                self.input(InputEvent::FocusChanged(value), shell);
            }
            Input(event) => {
                if !self.input(event, shell) {
                    if self.visible() && self.window.as_ref().is_some_and(LauncherView::dirty) {
                        shell.request_redraw();
                    }
                    return;
                }
            }
            Timer(TimerKind::Retell) => self.core.retell(),
            Timer(TimerKind::Pin | TimerKind::Permissions) => self.core.refresh_host(),
            Timer(TimerKind::HostCopied) => self.copied(false),
            Timer(TimerKind::Updates) => self.core.check_for_updates(false),
            Timer(TimerKind::Animation) => {
                if self.visible()
                    && self
                        .window
                        .as_ref()
                        .is_some_and(LauncherView::needs_animation)
                {
                    shell.request_redraw();
                }
                return;
            }
            Redraw => {
                if self.visible()
                    && let Some(view) = &mut self.window
                {
                    let (w, h, scale) = self.size;
                    if let Some(frame) = view.render(w, h, scale, Instant::now()) {
                        shell.present(frame.data(), w, h);
                        shell.set_bar(view.bar_regions());
                    }
                    self.sync_cursor(shell);
                    self.timer(
                        shell,
                        TimerKind::Animation,
                        self.window
                            .as_ref()
                            .is_some_and(LauncherView::needs_animation),
                        Duration::from_millis(16),
                    );
                }
                return;
            }
        }
        self.apply(shell);
    }

    fn sync_cursor(&mut self, shell: &mut dyn PlatformControl) {
        let cursor = self
            .window
            .as_ref()
            .map_or(CursorKind::Default, LauncherView::cursor);
        if cursor != self.cursor {
            self.cursor = cursor;
            shell.set_cursor(cursor);
        }
    }

    /// Local hover, scroll and editing do not require a fresh core snapshot.
    fn input(&mut self, event: InputEvent, shell: &mut dyn PlatformControl) -> bool {
        let Some(view) = &mut self.window else {
            return false;
        };
        let actions = view.input(event);
        let page = view.state().page;
        self.sync_cursor(shell);
        let changed = !actions.is_empty() || self.core.page() != page;
        self.core.navigated(page);
        for action in actions {
            self.action(action, shell);
        }
        changed
    }

    fn action(&mut self, a: UiAction, shell: &mut dyn PlatformControl) {
        use UiAction::*;
        let core = &mut self.core;
        match a {
            Act(i) => core.act(i),
            Forget(i) => core.forget(i),
            Pair(address, pin) => core.pair(&address, &pin),
            OpenSection(i) => {
                if let Some(&section) = Section::ALL.get(i) {
                    core.open_section(section);
                }
            }
            OpenDeviceSettings(i) => core.open_device(i),
            OpenHost => core.header_clicked(),
            OpenPermissions => core.open_permissions(),
            HostToggled(on) => core.toggle_host(on),
            HostPair => core.host_pair(),
            HostCancelPair => core.cancel_pairing(),
            HostDisconnect => core.disconnect_client(),
            HostCopyAddress => match system::copy_text(&core.snapshot().state.address) {
                Ok(()) => {
                    self.copied(true);
                    shell.set_timer(TimerKind::HostCopied, Some(Duration::from_secs(2)));
                }
                Err(error) => core.failed(error),
            },
            HostClientClipboard(i, on) => {
                if let Some(&key) = self.keys.get(i) {
                    core.clipboard(key, on);
                }
            }
            HostClientUnpair(i) => {
                if let Some(&key) = self.keys.get(i) {
                    core.unpair(key);
                }
            }
            HostNameEntered(name) => core.host_rename(&name),
            SetupChooseRole(share) => core.choose_role(share),
            SetupOpenScreenRecording => core.open_screen_recording(),
            SetupOpenAccessibility => core.open_accessibility(),
            SetupPermissionsContinue => core.continue_permissions(),
            SetupPermissionsBack => core.leave_permissions(false),
            SetupSkipHosting => core.leave_permissions(true),
            SetupDone => core.done(),
            SettingToggled(id, on) => core.change(&id, Change::Toggled(on)),
            SettingChosen(id, i) => core.change(&id, Change::Chosen(i)),
            SettingEntered(id, text) => core.change(&id, Change::Entered(text)),
            SettingTyped(id, text) => core.typed(id, text),
            LeftPage => core.left_page(),
            SettingReset(id) => core.change(&id, Change::Reset),
            NicknameEntered(name) => core.rename(&name),
            OpenSettings => core.open_settings(),
            OpenSettingsFile => {
                if let Err(error) = system::open_file(&core.settings_path()) {
                    core.failed(error);
                }
            }
            CheckForUpdates => core.check_for_updates(true),
            Update => core.update_now(),
            OpenReleaseNotes => {
                if let Some(url) = core.release_notes()
                    && let Err(error) = system::open_url(&url)
                {
                    core.failed(error);
                }
            }
            Minimize => shell.minimize_window(),
            CloseWindow => self.close(shell),
            DragWindow => shell.start_window_drag(),
            CopyText(text) => {
                if let Err(error) = system::copy_text(&text) {
                    core.failed(error);
                }
            }
            RequestPaste => shell.request_paste(),
        }
    }
    fn copied(&mut self, value: bool) {
        if let Some(view) = &mut self.window {
            let mut s = view.state().clone();
            s.host_copied = value;
            view.set_state(s);
        }
    }
    fn close(&mut self, shell: &mut dyn PlatformControl) {
        self.input(InputEvent::FocusChanged(false), shell);
        if self.core.close() {
            shell.quit();
        }
        if let Some(view) = self.window.take() {
            self.selected = view.state().selected;
            self.address.clone_from(&view.state().pair_address);
            self.keys.clear();
            self.size = (0, 0, 1.);
            self.cursor = CursorKind::Default;
            shell.set_timer(TimerKind::HostCopied, None);
            shell.close_window();
        }
    }
    fn visible(&self) -> bool {
        self.window.is_some() && !self.minimized && !self.occluded
    }
    fn timer(
        &mut self,
        shell: &mut dyn PlatformControl,
        kind: TimerKind,
        enabled: bool,
        interval: Duration,
    ) {
        if enabled && self.timers.insert(kind) {
            shell.set_timer(kind, Some(interval));
        } else if !enabled && self.timers.remove(&kind) {
            shell.set_timer(kind, None);
        }
    }
    fn sync_activity(&mut self, shell: &mut dyn PlatformControl) -> bool {
        let visible = self.visible();
        let watching = visible && !self.core.busy();
        let changed = self.mode.borrow().is_visible() != watching;
        if changed {
            self.mode.send_replace(if watching {
                WatchMode::visible_from_now()
            } else {
                WatchMode::Hidden
            });
        }
        self.timer(shell, TimerKind::Retell, visible, RETELL);
        self.timer(
            shell,
            TimerKind::Pin,
            visible && self.core.snapshot().state.pairing_pin.is_some(),
            Duration::from_secs(1),
        );
        self.timer(
            shell,
            TimerKind::Permissions,
            visible && self.core.poll_permissions(),
            PERMS_POLL,
        );
        if !visible {
            self.timer(shell, TimerKind::Animation, false, Duration::ZERO);
        }
        changed && watching
    }
    fn tray(&mut self, shell: &mut dyn PlatformControl) {
        let state = &self.core.snapshot().state;
        let tray = TrayState {
            busy: self.core.busy(),
            host_status: state.tray_status(),
            host_running: state.running,
            hosts: self
                .core
                .entries()
                .map(|entry| {
                    let action = entry.action();
                    TrayHost {
                        title: entry.tray_title(),
                        enabled: matches!(action, Some(Action::Connect | Action::Disconnect))
                            && self.core.may(action),
                    }
                })
                .collect(),
        };
        if self.tray.as_ref() != Some(&tray) {
            self.tray = Some(tray.clone());
            shell.set_tray(tray);
        }
    }
    fn apply(&mut self, shell: &mut dyn PlatformControl) {
        let mut updates = self.core.take_updates();
        if updates.quit {
            shell.quit();
        }
        self.timer(
            shell,
            TimerKind::Updates,
            self.core.settings().general.check_for_updates,
            UPDATE_CHECK,
        );
        if updates.cards || updates.host || updates.settings {
            self.tray(shell);
        }
        let light = match self.core.settings().general.theme {
            Theme::Light => true,
            Theme::Dark => false,
            Theme::System => self.system_light,
        };
        if updates.show_window
            && self.window.is_none()
            && let Err(error) = deskstream_client::text::check_system_fonts()
        {
            system::tell(&format!("Cannot display DeskStream. {error}"), true);
            updates.show_window = false;
        }
        if updates.show_window {
            self.minimized = false;
            self.occluded = false;
            self.reduced = !system::animates();
            if self.window.is_none() {
                self.window = Some(LauncherView::new(ViewState {
                    selected: self.selected,
                    pair_address: self.address.clone(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    host_default_name: engine::default_host_name(),
                    is_macos: cfg!(target_os = "macos"),
                    setup_device_noun: if cfg!(target_os = "macos") {
                        "Mac"
                    } else {
                        "PC"
                    }
                    .into(),
                    light_theme: light,
                    ..Default::default()
                }));
                updates.settings = true;
                self.cursor = CursorKind::Default;
                shell.open_window((DEFAULT_WIDTH, DEFAULT_HEIGHT), (360., 440.), light);
            }
        }
        let resumed = self.sync_activity(shell);
        let visible = self.visible();
        if updates.notice.is_some() || updates.clear_notices {
            self.notice = updates.notice;
        }
        let Some(view) = &mut self.window else {
            if let Some(error) = updates.pair_error {
                self.notice = Some(error);
            }
            if let Some(selected) = updates.selected {
                self.selected = selected;
            }
            if let Some(address) = updates.pair_address {
                self.address = address;
            }
            return;
        };
        let core = &self.core;
        let page = core.page();
        let old = view.state();
        let reduced = self.reduced || !visible;
        let mut s = old.clone();
        if s.light_theme != light {
            shell.set_window_theme(light);
            s.light_theme = light;
        }
        s.reduced_motion = reduced;
        if updates.clear_notices || page != s.page {
            s.page_notice.clear();
            s.host_notice.clear();
        }
        if page != s.page {
            s.open_select.clear();
            s.confirming_forget = false;
            s.confirming_unpair = -1;
        }
        if updates.settings || updates.host {
            s.sections = pages::links(core.settings(), core.system());
            show_host(core, &mut self.keys, &mut s);
        }
        if updates.settings {
            show_settings(core, &mut s);
        }
        if updates.cards || (visible && updates.readings) || resumed || updates.show_window {
            let now = SystemTime::now();
            s.hosts = core
                .entries()
                .map(|entry| {
                    let mut row = entry.row(now);
                    row.can_act &= core.may(entry.action());
                    row
                })
                .collect();
        }
        if let Some(index) = updates.selected {
            s.confirming_forget = false;
            s.selected = index;
        }
        if let Some(address) = updates.pair_address {
            s.pair_address = address;
            s.pair_pin.clear();
            s.pair_error.clear();
        }
        if let Some(error) = updates.pair_error {
            s.pair_error = error;
        }
        s.pairing = core.pairing();
        // Sessions starting and ending change whether updating may restart.
        s.update = core.update_view();
        let perms = core.permissions();
        s.perm_screen_recording = perms.screen_recording;
        s.perm_accessibility = perms.accessibility;
        s.perm_blackhole = perms.blackhole;
        s.setup_first_run = core.first_run();
        s.setup_step = core.step();
        s.host_return_page = core.host_return_page();
        s.page = page;
        if updates.show_window {
            s.double_click_ms = system::double_click_time() as u64;
            shell.focus_window();
        }
        if let Some(text) = self.notice.take() {
            match page {
                Page::Settings | Page::Section | Page::Device | Page::Setup => s.page_notice = text,
                Page::Host => s.host_notice = text,
                Page::Pair => s.pair_error = text,
                Page::Hosts => s.notice = text,
            }
        }
        view.set_state(s);
        if visible && view.dirty() {
            shell.request_redraw();
        }
        self.sync_cursor(shell);
    }
}

fn show_host(core: &Core, keys: &mut Vec<Fingerprint>, s: &mut ViewState) {
    let snapshot = core.snapshot();
    let state = &snapshot.state;
    let current: Vec<_> = snapshot.clients().iter().map(|c| c.fingerprint).collect();
    if current != *keys {
        // Confirmation belongs to the original client, even if pairing reorders rows.
        s.confirming_unpair = -1;
        *keys = current;
    }
    state.populate(s, snapshot.clients(), snapshot.active);
    s.host_name = core.settings().host.name.clone().unwrap_or_default();
    s.host_rows = pages::host_rows(core.settings(), core.system().mac_keep_displays);
}

fn show_settings(core: &Core, s: &mut ViewState) {
    let section = core.section();
    s.section_title = section.title().into();
    s.section_purpose = section.purpose().into();
    let settings = core.settings();
    s.section_rows = pages::rows(section, settings, core.system());
    if let Some(fp) = core.device()
        && let Some(entry) = core.entries().find(|entry| entry.known.fingerprint == fp)
    {
        s.device_name = entry.given_name().into();
        s.device_purpose = format!("{} · {}", entry.given_name(), entry.known.address);
        s.device_title = settings.display_name(fp, entry.given_name()).into();
        s.device_nickname = settings.device(fp).nickname.unwrap_or_default();
        s.device_rows = pages::device_rows(settings, fp);
    }
}
