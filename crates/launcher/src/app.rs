//! The launcher on Windows and macOS: the tray or menu bar icon, the window, a watch on each
//! paired device, the settings pages and the sessions it starts.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use deskstream_client::data::Data;
use deskstream_client::settings::{DeviceList, Host, Settings, Theme};
use deskstream_host::engine::{self, MacPermissions};
use deskstream_launcher::core::{self, Connections, System};
use deskstream_launcher::host_ui::paired_client_rows;
use deskstream_launcher::pages::{self, Change, Section};
use deskstream_launcher::rows::Action;
use deskstream_launcher::ui::{
    self, HostRow, Launcher, Motion, Page, PairedClientRow, SettingRow, Tray, TrayHost,
};
use deskstream_launcher::update;
use deskstream_launcher::watch::{WatchMode, watch};
use deskstream_net::Pin;
use deskstream_net::identity::{Fingerprint, Identity};
use deskstream_net::presence::PresenceEndpoint;
use deskstream_net::store::KnownHost;
use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::sync::watch;

use crate::frame;
use crate::host_control::HostController;
use crate::session;
use crate::system::{self, Instance};

/// How often "Last seen" and "Last used" catch up while nothing else changes.
const RETELL: Duration = Duration::from_secs(30);
/// How often macOS permission status polls while the Permissions checklist is open.
const PERMS_POLL: Duration = Duration::from_millis(750);

thread_local! {
    // Lives on the event loop's thread; work from other threads reaches it through `post`.
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Options for the desktop app window and tray.
pub struct Options {
    /// Wait in the tray or menu bar instead of opening the window, as at sign-in.
    pub background: bool,
    /// Where to keep this computer's client identity, paired devices and settings, instead of the
    /// per-user default.
    pub data_dir: Option<PathBuf>,
}

pub fn run(mut options: Options) -> Result<()> {
    // Absolute, so the sign-in entry finds the same place from any working directory.
    options.data_dir = options
        .data_dir
        .map(std::path::absolute)
        .transpose()
        .context("could not resolve the data directory")?;
    let data = Data::open(options.data_dir.clone())?;
    let Some(instance) = Instance::claim(data.dir())? else {
        return Ok(());
    };
    log_to(&data)?;
    tracing::info!(
        "deskstream {} keeps its data in {}",
        env!("CARGO_PKG_VERSION"),
        data.dir().display()
    );
    if let Err(error) = system::carry_over_sign_in(options.data_dir.as_deref()) {
        tracing::warn!("{error:#}");
    }
    // Read before the launcher writes its own file, from which it carries a setting over.
    let settings = data.settings();
    let theme = settings
        .as_ref()
        .map_or(Theme::System, |settings| settings.general.theme);
    let selector = slint::BackendSelector::new().backend_name("winit".into());
    #[cfg(target_os = "macos")]
    let selector = {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        let mut builder = winit::event_loop::EventLoop::with_user_event();
        // Start in menu-bar mode so `--background` never flashes a Dock icon; `open()` switches
        // to Regular when showing the window.
        builder.with_activation_policy(ActivationPolicy::Accessory);
        selector.with_winit_event_loop_builder(builder)
    };
    selector
        // In its theme from the first frame, so the title bar never flashes the other colour.
        .with_winit_window_attributes_hook(move |attributes| {
            let attributes = attributes.with_theme(title_bar(theme));
            #[cfg(windows)]
            let attributes = {
                use winit::platform::windows::WindowAttributesExtWindows;
                // Without Windows' frame the shadow and rounded corners would go too.
                attributes.with_undecorated_shadow(true)
            };
            attributes
        })
        .select()
        .context("could not start the window system")?;

    let app = App::new(data, options.data_dir, settings)?;
    let show = app.core.show_on_start(options.background);
    wire_tray(&app.tray);
    APP.with(|cell| *cell.borrow_mut() = Some(app));

    // Starting deskstream again while it waits in the tray opens it as a start would.
    instance.listen(|| {
        post(|app| {
            app.core.open();
            app.core.connect_on_reopen();
        });
    })?;
    if show {
        with_app(|app| {
            app.core.open();
            app.core.connect_on_open();
        });
    }
    slint::run_event_loop_until_quit().context("the window system stopped")?;
    // Stops the watches and their runtime before the process ends.
    APP.with(|cell| cell.borrow_mut().take());
    Ok(())
}

fn log_to(data: &Data) -> Result<()> {
    std::fs::create_dir_all(data.dir())
        .with_context(|| format!("could not create {}", data.dir().display()))?;
    let path = data.dir().join("launcher.log");
    let file = std::fs::File::create(&path)
        .with_context(|| format!("could not create {}", path.display()))?;
    use tracing_subscriber::prelude::*;

    let filter = crate::log_filter(std::env::var("RUST_LOG").ok().as_deref());
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(Mutex::new(file))
                .with_ansi(false),
        )
        .init();
    Ok(())
}

type Core = core::Launcher<HostController, Network, Desktop>;
type ClientKeys = Rc<RefCell<Vec<Fingerprint>>>;

fn dispatch(f: impl FnOnce(&mut Core) + 'static) {
    with_app(move |app| f(&mut app.core));
}

fn act(index: i32) {
    if let Ok(index) = usize::try_from(index) {
        dispatch(move |core| core.act(index));
    }
}

fn wire(window: &Launcher, keys: ClientKeys) {
    window.on_act(act);
    window.on_forget(|index| {
        if let Ok(index) = usize::try_from(index) {
            dispatch(move |core| core.forget(index));
        }
    });
    window.on_pair(|address, pin| dispatch(move |core| core.pair(&address, &pin)));
    let ui = window.as_weak();
    window.on_dismiss_notice(move || {
        if let Some(ui) = ui.upgrade() {
            ui.set_notice("".into());
        }
    });
    window.on_open_section(|index| {
        if let Ok(index) = usize::try_from(index)
            && let Some(&section) = Section::ALL.get(index)
        {
            dispatch(move |core| core.open_section(section));
        }
    });
    window.on_open_device_settings(|index| {
        if let Ok(index) = usize::try_from(index) {
            dispatch(move |core| core.open_device(index));
        }
    });
    window.on_open_host(|| dispatch(Core::header_clicked));
    window.on_open_permissions(|| dispatch(Core::open_permissions));
    window.on_host_toggled(|on| dispatch(move |core| core.toggle_host(on)));
    window.on_host_pair(|| dispatch(Core::host_pair));
    window.on_host_cancel_pair(|| dispatch(Core::cancel_pairing));
    window.on_host_disconnect(|| dispatch(|core| core.disconnect_client()));
    window.on_host_copy_address(|| with_app(App::host_copy_address));
    // Resolve the rendered row before dispatch, which can be deferred on reentry.
    let key = move |index: i32| keys.borrow().get(usize::try_from(index).ok()?).copied();
    let clipboard_key = key.clone();
    window.on_host_client_clipboard(move |index, on| {
        if let Some(fp) = clipboard_key(index) {
            dispatch(move |core| core.clipboard(fp, on));
        }
    });
    window.on_host_client_unpair(move |index| {
        if let Some(fp) = key(index) {
            dispatch(move |core| core.unpair(fp));
        }
    });
    window.on_host_name_entered(|name| dispatch(move |core| core.host_rename(&name)));
    window.on_setup_choose_role(|share| dispatch(move |core| core.choose_role(share)));
    window.on_setup_open_screen_recording(|| dispatch(Core::open_screen_recording));
    window.on_setup_open_accessibility(|| dispatch(Core::open_accessibility));
    window.on_setup_permissions_continue(|| dispatch(Core::continue_permissions));
    window.on_setup_permissions_back(|| dispatch(|core| core.leave_permissions(false)));
    window.on_setup_skip_hosting(|| dispatch(|core| core.leave_permissions(true)));
    window.on_setup_done(|| dispatch(Core::done));
    window.on_setting_toggled(|id, on| dispatch(move |core| core.change(&id, Change::Toggled(on))));
    window.on_setting_chosen(|id, index| {
        dispatch(move |core| core.change(&id, Change::Chosen(index)))
    });
    window.on_setting_entered(|id, text| {
        dispatch(move |core| core.change(&id, Change::Entered(text.into())))
    });
    window.on_setting_typed(|id, text| dispatch(move |core| core.typed(id.into(), text.into())));
    window.on_left_page(|| dispatch(Core::left_page));
    window.on_setting_reset(|id| dispatch(move |core| core.change(&id, Change::Reset)));
    window.on_nickname_entered(|nickname| dispatch(move |core| core.rename(&nickname)));
    window.on_open_settings(|| dispatch(Core::open_settings));
    window.on_open_settings_file(|| {
        dispatch(|core| {
            if let Err(error) = system::open_file(&core.settings_path()) {
                core.failed(error);
            }
        })
    });
    let ui = window.as_weak();
    window.on_minimize(move || {
        if let Some(ui) = ui.upgrade() {
            ui.window().set_minimized(true);
        }
    });
    // As Windows' own close button would: the window's close request decides tray or quit.
    let ui = window.as_weak();
    window.on_close_window(move || {
        if let Some(ui) = ui.upgrade() {
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        }
    });
    let ui = window.as_weak();
    window.on_drag_window(move || {
        if let Some(ui) = ui.upgrade() {
            ui.window().with_winit_window(frame::start_drag);
        }
    });
    let ui = window.as_weak();
    window.on_bar_changed(move || {
        if let Some(ui) = ui.upgrade() {
            frame::remember_bar(&ui);
        }
    });
    window.window().on_close_requested(|| {
        with_app(|app| {
            // Keep hosting alive in the tray/menu bar when the window closes; Tray -> Quit exits.
            if app.core.close() {
                // Only fails when the loop has already stopped.
                let _ = slint::quit_event_loop();
            } else {
                // Slint releases its show() reference on HideWindow.
                if let Some(window) = app.window.take() {
                    app.selected = window.ui.get_selected();
                    app.address = window.ui.get_pair_address();
                }
                app.occluded = false;
                frame::hide_app();
            }
        });
        slint::CloseRequestResponse::HideWindow
    });
}

fn wire_tray(tray: &Tray) {
    tray.on_open(|| dispatch(Core::open));
    tray.on_open_host(|| {
        with_app(|app| {
            app.core.open();
            app.core.open_host(Page::Hosts);
        });
    });
    tray.on_pair_host(|| {
        with_app(|app| {
            app.core.open();
            app.core.open_host(Page::Hosts);
            app.core.host_pair();
        });
    });
    tray.on_act(act);
    tray.on_quit(|| {
        // Only fails when the loop has already stopped, which is what quitting asks for.
        let _ = slint::quit_event_loop();
    });
}

fn with_app(f: impl FnOnce(&mut App) + 'static) {
    APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut app) => {
            if let Some(app) = app.as_mut() {
                if let Some(window) = &app.window {
                    app.core.navigated(window.ui.get_page());
                }
                f(app);
                app.apply();
            }
        }
        // A window call made from inside `f` delivered an event straight away; it waits its turn.
        Err(_) => slint::Timer::single_shot(Duration::ZERO, move || with_app(f)),
    });
}

/// Runs `f` on the event loop's thread.
fn post(f: impl FnOnce(&mut App) + Send + 'static) {
    // Fails only once the event loop has stopped, when there is nothing left to tell.
    let _ = slint::invoke_from_event_loop(move || with_app(f));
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
    endpoint: Arc<PresenceEndpoint>,
    mode: watch::Receiver<WatchMode>,
    runtime: tokio::runtime::Handle,
    identity: Arc<Identity>,
    data_dir: Option<PathBuf>,
}

struct Watch(tokio::task::JoinHandle<()>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Connections for Network {
    type Watch = Watch;

    fn watch(&self, id: u64, host: KnownHost) -> Watch {
        Watch(self.runtime.spawn(watch(
            Arc::clone(&self.endpoint),
            Arc::clone(&self.identity),
            host,
            self.mode.clone(),
            move |observation| {
                post(move |app| app.core.observe(id, observation));
            },
        )))
    }

    fn pair(&self, address: String, host: Host, pin: Pin) {
        let identity = Arc::clone(&self.identity);
        self.runtime.spawn(async move {
            let paired = deskstream_client::pair_device(&identity, &address, &host, &pin).await;
            post(move |app| app.core.paired(&address, paired));
        });
    }

    fn start(&self, address: &str) -> Result<Box<dyn FnOnce()>> {
        let (running, disconnect) = session::start(self.data_dir.as_deref(), address)?;
        std::thread::Builder::new()
            .name("deskstream-session".into())
            .spawn(move || {
                let ended = running.wait();
                post(move |app| app.core.ended(ended));
            })
            .context("could not start the session's thread")?;
        Ok(Box::new(move || disconnect.send()))
    }
}

struct Window {
    ui: Launcher,
    keys: ClientKeys,
    rows: Rc<VecModel<HostRow>>,
    /// Updated in place, so a control that changes keeps its element and animates.
    section_rows: Rc<VecModel<SettingRow>>,
    device_rows: Rc<VecModel<SettingRow>>,
    paired_clients: Rc<VecModel<PairedClientRow>>,
    host_rows: Rc<VecModel<SettingRow>>,
}

struct App {
    window: Option<Window>,
    selected: i32,
    address: slint::SharedString,
    notice: Option<String>,
    mode: watch::Sender<WatchMode>,
    occluded: bool,
    reduced: bool,
    retell_timer: slint::Timer,
    tray: Tray,
    // The core owns RunningHost and the watches. Drop them before their runtime.
    core: Core,
    _runtime: tokio::runtime::Runtime,
    tray_hosts: Rc<VecModel<TrayHost>>,
    /// Ticks once a second only while a pairing PIN is open so its countdown stays current.
    pin_timer: slint::Timer,
    /// Polls macOS permissions every 750 ms only while the Permissions checklist is open.
    perms_timer: slint::Timer,
}

impl App {
    fn new(data: Data, data_dir: Option<PathBuf>, settings: Result<Settings>) -> Result<Self> {
        let identity = Arc::new(data.identity()?);

        let tray = Tray::new().context("could not create the tray icon")?;
        let runtime = engine::launcher_runtime()?;
        let (mode, receiver) = watch::channel(WatchMode::Hidden);
        let tray_hosts = Rc::new(VecModel::default());
        tray.set_hosts(ModelRc::from(Rc::clone(&tray_hosts)));
        let host = HostController::new(data_dir.clone(), runtime.handle().clone(), |paired| {
            post(move |app| app.core.host_changed(paired));
        });
        let network = Network {
            endpoint: Arc::default(),
            mode: receiver,
            runtime: runtime.handle().clone(),
            identity,
            data_dir: data_dir.clone(),
        };
        let core = Core::new(data, settings, host, network, Desktop(data_dir))?;
        let mut app = Self {
            window: None,
            mode,
            occluded: false,
            reduced: false,
            retell_timer: slint::Timer::default(),
            selected: -1,
            address: slint::SharedString::default(),
            notice: None,
            tray,
            core,
            _runtime: runtime,
            tray_hosts,
            pin_timer: slint::Timer::default(),
            perms_timer: slint::Timer::default(),
        };
        app.apply();
        Ok(app)
    }

    fn create_window(&self) -> Result<Window> {
        let view = Window {
            ui: Launcher::new().context("could not create the window")?,
            keys: ClientKeys::default(),
            rows: Rc::default(),
            section_rows: Rc::default(),
            device_rows: Rc::default(),
            paired_clients: Rc::default(),
            host_rows: Rc::default(),
        };
        let window = &view.ui;
        window.set_hosts(ModelRc::from(Rc::clone(&view.rows)));
        window.set_section_rows(ModelRc::from(Rc::clone(&view.section_rows)));
        window.set_device_rows(ModelRc::from(Rc::clone(&view.device_rows)));
        window.set_paired_clients(ModelRc::from(Rc::clone(&view.paired_clients)));
        window.set_host_rows(ModelRc::from(Rc::clone(&view.host_rows)));
        window.set_version(env!("CARGO_PKG_VERSION").into());
        // The title bar is the launcher's own: once the window exists, Windows asks it where
        // the bar and edges are, and it follows focus.
        let bar = window.as_weak();
        let installed = std::cell::Cell::new(false);
        window.window().on_winit_window_event(move |window, event| {
            if let Some(ui) = bar.upgrade() {
                if !installed.replace(true) {
                    window.with_winit_window(|window| frame::install(window, &ui));
                }
                frame::window_event(&ui, event);
                match event {
                    winit::event::WindowEvent::Occluded(value) => {
                        let value = *value;
                        post(move |app| app.occluded = value);
                    }
                    winit::event::WindowEvent::Resized(_)
                    | winit::event::WindowEvent::Focused(_) => post(|_| {}),
                    _ => (),
                }
            }
            if matches!(event, winit::event::WindowEvent::ThemeChanged(_)) {
                post(|app| app.apply_theme());
            }
            slint::winit_030::EventResult::Propagate
        });
        // The backend sizes a new window to its content, which is short while the list is empty.
        window.window().set_size(slint::LogicalSize::new(
            deskstream_launcher::DEFAULT_WIDTH,
            deskstream_launcher::DEFAULT_HEIGHT,
        ));
        window.set_host_default_name(engine::default_host_name().into());
        window.set_is_macos(cfg!(target_os = "macos"));
        window.set_setup_device_noun(
            if cfg!(target_os = "macos") {
                "Mac"
            } else {
                "PC"
            }
            .into(),
        );
        window.set_selected(self.selected);
        window.set_pair_address(self.address.clone());
        wire(window, Rc::clone(&view.keys));
        Ok(view)
    }

    fn sync_activity(&self, opening: bool) -> (bool, bool) {
        let visible = !self.occluded
            && self.window.as_ref().is_some_and(|view| {
                opening
                    || !view
                        .ui
                        .window()
                        .with_winit_window(|w| w.is_minimized())
                        .flatten()
                        .unwrap_or(false)
            });
        let watching = visible && !self.core.busy();
        let mode = if watching {
            WatchMode::Visible
        } else {
            WatchMode::Hidden
        };
        if *self.mode.borrow() != mode {
            self.mode.send_replace(mode);
        }
        if visible {
            if !self.retell_timer.running() {
                self.retell_timer
                    .start(slint::TimerMode::Repeated, RETELL, || {
                        dispatch(Core::retell)
                    });
            }
        } else if self.retell_timer.running() {
            self.retell_timer.stop();
        }
        poll(
            &self.perms_timer,
            visible && self.core.poll_permissions(),
            PERMS_POLL,
        );
        poll(
            &self.pin_timer,
            visible && self.core.snapshot().state.pairing_pin.is_some(),
            Duration::from_secs(1),
        );
        (visible, watching)
    }

    fn apply(&mut self) {
        let mut updates = self.core.take_updates();
        if updates.cards {
            self.update_tray();
        }
        if updates.host || updates.settings {
            let state = &self.core.snapshot().state;
            self.tray.set_host_status(state.tray_status().into());
            self.tray.set_host_running(state.running);
        }
        if updates.show_window {
            self.occluded = false;
            self.reduced = !system::animates();
            if self.window.is_none() {
                match self.create_window() {
                    Ok(window) => self.window = Some(window),
                    Err(error) => tracing::error!("{error:#}"),
                }
                updates.settings = true;
            }
        }
        let was_watching = *self.mode.borrow() == WatchMode::Visible;
        let (visible, watching) = self.sync_activity(updates.show_window);
        if updates.notice.is_some() || updates.clear_notices {
            self.notice = updates.notice;
        }
        let Some(view) = &self.window else {
            if let Some(error) = updates.pair_error {
                self.notice = Some(error);
            }
            if let Some(selected) = updates.selected {
                self.selected = selected;
            }
            if let Some(address) = updates.pair_address {
                self.address = address.into();
            }
            return;
        };
        let window = &view.ui;
        window
            .global::<Motion>()
            .set_reduced(self.reduced || !visible);
        let page = self.core.page();
        if updates.clear_notices || page != window.get_page() {
            window.set_page_notice("".into());
            window.set_host_notice("".into());
        }
        if page != window.get_page() {
            window.set_open_select("".into());
            window.set_confirming_forget(false);
            window.set_confirming_unpair(-1);
        }
        if updates.settings || updates.host {
            window.set_sections(ModelRc::from(Rc::new(VecModel::from(pages::links(
                self.core.settings(),
                self.core.system(),
            )))));
            self.show_host(view);
        }
        if updates.settings {
            self.show_settings(view);
            self.apply_theme();
        }
        if updates.cards
            || (visible && updates.readings)
            || (watching && !was_watching)
            || updates.show_window
        {
            self.retell(view);
        }
        if let Some(index) = updates.selected {
            window.set_confirming_forget(false);
            window.set_selected(index);
        }
        if let Some(address) = updates.pair_address {
            window.set_pair_address(address.into());
            window.set_pair_pin("".into());
            window.set_pair_error("".into());
        }
        if let Some(error) = updates.pair_error {
            window.set_pair_error(error.into());
        }
        window.set_pairing(self.core.pairing());
        let perms = self.core.permissions();
        window.set_perm_screen_recording(perms.screen_recording);
        window.set_perm_accessibility(perms.accessibility);
        window.set_perm_blackhole(perms.blackhole);
        window.set_setup_first_run(self.core.first_run());
        window.set_setup_step(self.core.step());
        window.set_host_return_page(self.core.host_return_page());
        window.set_page(page);
        if updates.show_window {
            self.show_window(window);
        }
        if let Some(text) = self.notice.take() {
            match page {
                Page::Settings | Page::Section | Page::Device | Page::Setup => {
                    window.set_page_notice(text.into())
                }
                Page::Host => window.set_host_notice(text.into()),
                Page::Pair => window.set_pair_error(text.into()),
                Page::Hosts => window.set_notice(text.into()),
            }
        }
    }

    /// Brings the window and every device's card up to date.
    fn retell(&self, view: &Window) {
        let now = SystemTime::now();
        let rows = self
            .core
            .entries()
            .map(|entry| {
                let mut row = entry.row(now);
                row.can_act &= self.core.may(entry.action());
                row
            })
            .collect();
        update(&view.rows, rows);
    }

    fn update_tray(&self) {
        let tray_hosts: Vec<_> = self
            .core
            .entries()
            .map(|entry| {
                let action = entry.action();
                TrayHost {
                    title: entry.tray_title().into(),
                    enabled: matches!(action, Some(Action::Connect | Action::Disconnect))
                        && self.core.may(action),
                }
            })
            .collect();
        if self.tray_hosts.iter().ne(tray_hosts.iter().cloned()) {
            update(&self.tray_hosts, tray_hosts);
        }
        self.tray.set_busy(self.core.busy());
    }

    fn show_window(&self, window: &Launcher) {
        // Read on each opening, so a change in Settings applies without a restart.
        let motion = window.global::<Motion>();
        motion.set_double_click(system::double_click_time());
        frame::show_app();
        if let Err(error) = window.show() {
            tracing::error!("could not show the window: {error}");
            return;
        }
        window.window().with_winit_window(|window| {
            window.set_minimized(false);
            window.focus_window();
        });
        self.apply_theme();
    }

    /// Light or dark as the settings say, or as Windows' apps are.
    fn apply_theme(&self) {
        let Some(view) = &self.window else {
            return;
        };
        let window = &view.ui;
        let theme = self.core.settings().general.theme;
        // Before the window first shows there is none to ask, and it starts dark.
        let shown = window
            .window()
            .with_winit_window(|window| {
                window.set_theme(title_bar(theme));
                window.theme()
            })
            .flatten();
        let light = match theme {
            Theme::Light => true,
            Theme::Dark => false,
            Theme::System => shown == Some(winit::window::Theme::Light),
        };
        window.global::<ui::Theme>().set_light(light);
    }

    fn host_copy_address(&mut self) {
        let Some(view) = &self.window else {
            return;
        };
        if let Err(error) = system::copy_text(&self.core.snapshot().state.address) {
            self.core.failed(error);
            return;
        }
        let window = &view.ui;
        window.set_host_copied(true);
        let ui = window.as_weak();
        slint::Timer::single_shot(Duration::from_secs(2), move || {
            if let Some(ui) = ui.upgrade() {
                ui.set_host_copied(false);
            }
        });
    }

    fn show_host(&self, view: &Window) {
        let window = &view.ui;
        let snapshot = self.core.snapshot();
        let state = &snapshot.state;
        let keys: Vec<_> = snapshot
            .clients()
            .iter()
            .map(|client| client.fingerprint)
            .collect();
        if keys != *view.keys.borrow() {
            // A confirmation belongs to the original client, even if a pairing reorders rows.
            window.set_confirming_unpair(-1);
            view.keys.replace(keys);
        }
        let paired = paired_client_rows(snapshot.clients(), snapshot.active);
        let (badge, badge_tone) = state.header_badge();
        let (status, status_tone, detail) = state.status_card();
        window.set_host_badge(badge.into());
        window.set_host_badge_tone(badge_tone);
        window.set_host_enabled(state.enabled);
        window.set_host_running(state.running);
        window.set_host_status(status.into());
        window.set_host_status_tone(status_tone);
        window.set_host_detail(detail.into());
        window.set_host_address(state.address.clone().into());
        window.set_host_session_client(state.session_client.as_deref().unwrap_or_default().into());
        window.set_host_pin(state.pairing_pin.as_deref().unwrap_or_default().into());
        window.set_host_pin_countdown(state.countdown_text().into());
        window.set_host_name(
            self.core
                .settings()
                .host
                .name
                .as_deref()
                .unwrap_or_default()
                .into(),
        );
        update(&view.paired_clients, paired);
        update(
            &view.host_rows,
            pages::host_rows(self.core.settings(), self.core.system().mac_keep_displays),
        );
    }

    fn show_settings(&self, view: &Window) {
        let window = &view.ui;
        let section = self.core.section();
        window.set_section_title(section.title().into());
        window.set_section_purpose(section.purpose().into());
        let settings = self.core.settings();
        update(
            &view.section_rows,
            pages::rows(section, settings, self.core.system()),
        );
        if let Some(fingerprint) = self.core.device()
            && let Some(entry) = self
                .core
                .entries()
                .find(|entry| entry.known.fingerprint == fingerprint)
        {
            window.set_device_name(entry.given_name().into());
            window.set_device_purpose(
                format!(
                    "{} at {}. What you set here replaces Settings for this device only. The arrow \
                 puts one back.",
                    entry.given_name(),
                    entry.known.address
                )
                .into(),
            );
            let title = settings.display_name(fingerprint, entry.given_name());
            window.set_device_title(title.into());
            window.set_device_nickname(
                settings
                    .device(fingerprint)
                    .nickname
                    .unwrap_or_default()
                    .into(),
            );
            update(&view.device_rows, pages::device_rows(settings, fingerprint));
        }
    }
}

fn poll(timer: &slint::Timer, active: bool, interval: Duration) {
    if active && !timer.running() {
        timer.start(slint::TimerMode::Repeated, interval, || {
            dispatch(Core::refresh_host)
        });
    } else if !active && timer.running() {
        timer.stop();
    }
}

/// The title bar's theme for `theme`: None follows Windows.
fn title_bar(theme: Theme) -> Option<winit::window::Theme> {
    match theme {
        Theme::System => None,
        Theme::Light => Some(winit::window::Theme::Light),
        Theme::Dark => Some(winit::window::Theme::Dark),
    }
}
