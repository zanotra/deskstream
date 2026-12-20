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
use deskstream_launcher::watch::watch;
use deskstream_net::Pin;
use deskstream_net::identity::{Fingerprint, Identity};
use deskstream_net::store::KnownHost;
use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, ModelRc, VecModel};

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
    let keys = Rc::clone(&app.keys);
    let window = app.window.clone_strong();
    let tray = app.tray.clone_strong();
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    wire(&window, &tray, keys);

    // Starting deskstream again while it waits in the tray opens it as a start would.
    instance.listen(|| {
        post(|app| {
            app.open();
            app.core.connect_on_reopen();
        });
    })?;
    let retell = slint::Timer::default();
    retell.start(slint::TimerMode::Repeated, RETELL, || {
        dispatch(Core::retell)
    });
    if show {
        with_app(|app| {
            app.open();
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
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(Mutex::new(file))
        .with_ansi(false)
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

fn wire(window: &Launcher, tray: &Tray, keys: ClientKeys) {
    window.on_act(act);
    window.on_forget(|index| {
        if let Ok(index) = usize::try_from(index) {
            dispatch(move |core| core.forget(index));
        }
    });
    window.on_pair(|address, pin| dispatch(move |core| core.pair(&address, &pin)));
    window.on_dismiss_notice(|| with_app(|app| app.window.set_notice("".into())));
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
                frame::hide_app();
            }
        });
        slint::CloseRequestResponse::HideWindow
    });
    tray.on_open(|| with_app(App::open));
    tray.on_open_host(|| {
        with_app(|app| {
            app.open();
            app.core.open_host(Page::Hosts);
        });
    });
    tray.on_pair_host(|| {
        with_app(|app| {
            app.open();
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
                app.core.navigated(app.window.get_page());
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
            Arc::clone(&self.identity),
            host,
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

struct App {
    window: Launcher,
    tray: Tray,
    // The core owns RunningHost and the watches. Drop them before their runtime.
    core: Core,
    _runtime: tokio::runtime::Runtime,
    keys: ClientKeys,
    rows: Rc<VecModel<HostRow>>,
    tray_hosts: Rc<VecModel<TrayHost>>,
    /// Updated in place, so a control that changes keeps its element and animates.
    section_rows: Rc<VecModel<SettingRow>>,
    device_rows: Rc<VecModel<SettingRow>>,
    paired_clients: Rc<VecModel<PairedClientRow>>,
    host_rows: Rc<VecModel<SettingRow>>,
    /// Ticks once a second only while a pairing PIN is open so its countdown stays current.
    pin_timer: slint::Timer,
    /// Polls macOS permissions every 750 ms only while the Permissions checklist is open.
    perms_timer: slint::Timer,
}

impl App {
    fn new(data: Data, data_dir: Option<PathBuf>, settings: Result<Settings>) -> Result<Self> {
        let identity = Arc::new(data.identity()?);
        let window = Launcher::new().context("could not create the window")?;
        let tray = Tray::new().context("could not create the tray icon")?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("deskstream-watch")
            .enable_all()
            .build()
            .context("could not start the network runtime")?;
        let rows = Rc::new(VecModel::default());
        let tray_hosts = Rc::new(VecModel::default());
        let section_rows = Rc::new(VecModel::default());
        let device_rows = Rc::new(VecModel::default());
        let paired_clients = Rc::new(VecModel::default());
        let host_rows = Rc::new(VecModel::default());
        window.set_hosts(ModelRc::from(Rc::clone(&rows)));
        window.set_section_rows(ModelRc::from(Rc::clone(&section_rows)));
        window.set_device_rows(ModelRc::from(Rc::clone(&device_rows)));
        window.set_paired_clients(ModelRc::from(Rc::clone(&paired_clients)));
        window.set_host_rows(ModelRc::from(Rc::clone(&host_rows)));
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
            }
            if matches!(event, winit::event::WindowEvent::ThemeChanged(_)) {
                post(App::apply_theme);
            }
            slint::winit_030::EventResult::Propagate
        });
        // The backend sizes a new window to its content, which is short while the list is empty.
        window.window().set_size(slint::LogicalSize::new(
            deskstream_launcher::DEFAULT_WIDTH,
            deskstream_launcher::DEFAULT_HEIGHT,
        ));
        tray.set_hosts(ModelRc::from(Rc::clone(&tray_hosts)));
        let host = HostController::new(data_dir.clone(), runtime.handle().clone(), |paired| {
            post(move |app| app.core.host_changed(paired));
        });
        let network = Network {
            runtime: runtime.handle().clone(),
            identity,
            data_dir: data_dir.clone(),
        };
        let core = Core::new(data, settings, host, network, Desktop(data_dir))?;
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
        let mut app = Self {
            window,
            tray,
            core,
            _runtime: runtime,
            keys: ClientKeys::default(),
            rows,
            tray_hosts,
            section_rows,
            device_rows,
            paired_clients,
            host_rows,
            pin_timer: slint::Timer::default(),
            perms_timer: slint::Timer::default(),
        };
        app.apply();
        Ok(app)
    }

    fn apply(&mut self) {
        let updates = self.core.take_updates();
        let page = self.core.page();
        if updates.clear_notices || page != self.window.get_page() {
            self.window.set_page_notice("".into());
            self.window.set_host_notice("".into());
        }
        if page != self.window.get_page() {
            self.window.set_open_select("".into());
            self.window.set_confirming_forget(false);
            self.window.set_confirming_unpair(-1);
        }
        if updates.settings || updates.host {
            self.window
                .set_sections(ModelRc::from(Rc::new(VecModel::from(pages::links(
                    self.core.settings(),
                    self.core.system(),
                )))));
            self.show_host();
        }
        if updates.settings {
            self.show_settings();
            self.apply_theme();
        }
        if updates.cards {
            self.retell();
        }
        if let Some(index) = updates.selected {
            self.window.set_confirming_forget(false);
            self.window.set_selected(index);
        }
        if let Some(address) = updates.pair_address {
            self.window.set_pair_address(address.into());
            self.window.set_pair_pin("".into());
            self.window.set_pair_error("".into());
        }
        if let Some(error) = updates.pair_error {
            self.window.set_pair_error(error.into());
        }
        self.window.set_pairing(self.core.pairing());
        let perms = self.core.permissions();
        self.window
            .set_perm_screen_recording(perms.screen_recording);
        self.window.set_perm_accessibility(perms.accessibility);
        self.window.set_perm_blackhole(perms.blackhole);
        self.window.set_setup_first_run(self.core.first_run());
        self.window.set_setup_step(self.core.step());
        self.window
            .set_host_return_page(self.core.host_return_page());
        self.window.set_page(page);
        poll(&self.perms_timer, self.core.poll_permissions(), PERMS_POLL);
        poll(
            &self.pin_timer,
            self.core.snapshot().state.pairing_pin.is_some(),
            Duration::from_secs(1),
        );
        if updates.show_window {
            self.show_window();
        }
        if let Some(text) = updates.notice {
            match page {
                Page::Settings | Page::Section | Page::Device | Page::Setup => {
                    self.window.set_page_notice(text.into())
                }
                Page::Host => self.window.set_host_notice(text.into()),
                Page::Pair => self.window.set_pair_error(text.into()),
                Page::Hosts => self.window.set_notice(text.into()),
            }
        }
    }

    /// Brings the window and every device's card up to date.
    fn retell(&mut self) {
        let now = SystemTime::now();
        let busy = self.core.busy();
        let rows = self
            .core
            .entries()
            .map(|entry| {
                let mut row = entry.row(now);
                row.can_act &= self.core.may(entry.action());
                row
            })
            .collect();
        update(&self.rows, rows);
        let tray_hosts = self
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
        update(&self.tray_hosts, tray_hosts);
        self.tray.set_busy(busy);
    }

    fn open(&mut self) {
        self.core.open();
        self.show_window();
    }

    fn show_window(&mut self) {
        // Read on each opening, so a change in Settings applies without a restart.
        let motion = self.window.global::<Motion>();
        motion.set_reduced(!system::animates());
        motion.set_double_click(system::double_click_time());
        frame::show_app();
        if let Err(error) = self.window.show() {
            tracing::error!("could not show the window: {error}");
            return;
        }
        self.window.window().with_winit_window(|window| {
            window.set_minimized(false);
            window.focus_window();
        });
        self.apply_theme();
    }

    /// Light or dark as the settings say, or as Windows' apps are.
    fn apply_theme(&mut self) {
        let theme = self.core.settings().general.theme;
        // Before the window first shows there is none to ask, and it starts dark.
        let shown = self
            .window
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
        self.window.global::<ui::Theme>().set_light(light);
    }

    fn host_copy_address(&mut self) {
        if let Err(error) = system::copy_text(&self.core.snapshot().state.address) {
            self.core.failed(error);
            return;
        }
        self.window.set_host_copied(true);
        let ui = self.window.as_weak();
        slint::Timer::single_shot(Duration::from_secs(2), move || {
            if let Some(ui) = ui.upgrade() {
                ui.set_host_copied(false);
            }
        });
    }

    fn show_host(&self) {
        let snapshot = self.core.snapshot();
        let state = &snapshot.state;
        let keys: Vec<_> = snapshot
            .clients()
            .iter()
            .map(|client| client.fingerprint)
            .collect();
        if keys != *self.keys.borrow() {
            // A confirmation belongs to the original client, even if a pairing reorders rows.
            self.window.set_confirming_unpair(-1);
            self.keys.replace(keys);
        }
        let paired = paired_client_rows(snapshot.clients(), snapshot.active);
        let (badge, badge_tone) = state.header_badge();
        let (status, status_tone, detail) = state.status_card();
        self.window.set_host_badge(badge.into());
        self.window.set_host_badge_tone(badge_tone);
        self.window.set_host_enabled(state.enabled);
        self.window.set_host_running(state.running);
        self.window.set_host_status(status.into());
        self.window.set_host_status_tone(status_tone);
        self.window.set_host_detail(detail.into());
        self.window.set_host_address(state.address.clone().into());
        self.window
            .set_host_session_client(state.session_client.as_deref().unwrap_or_default().into());
        self.window
            .set_host_pin(state.pairing_pin.as_deref().unwrap_or_default().into());
        self.window
            .set_host_pin_countdown(state.countdown_text().into());
        self.window.set_host_name(
            self.core
                .settings()
                .host
                .name
                .as_deref()
                .unwrap_or_default()
                .into(),
        );
        update(&self.paired_clients, paired);
        update(
            &self.host_rows,
            pages::host_rows(self.core.settings(), self.core.system().mac_keep_displays),
        );
        self.tray.set_host_status(state.tray_status().into());
        self.tray.set_host_running(state.running);
    }

    fn show_settings(&self) {
        let section = self.core.section();
        self.window.set_section_title(section.title().into());
        self.window.set_section_purpose(section.purpose().into());
        let settings = self.core.settings();
        update(
            &self.section_rows,
            pages::rows(section, settings, self.core.system()),
        );
        if let Some(fingerprint) = self.core.device()
            && let Some(entry) = self
                .core
                .entries()
                .find(|entry| entry.known.fingerprint == fingerprint)
        {
            self.window.set_device_name(entry.given_name().into());
            self.window.set_device_purpose(
                format!(
                    "{} at {}. What you set here replaces Settings for this device only. The arrow \
                 puts one back.",
                    entry.given_name(),
                    entry.known.address
                )
                .into(),
            );
            let title = settings.display_name(fingerprint, entry.given_name());
            self.window.set_device_title(title.into());
            self.window.set_device_nickname(
                settings
                    .device(fingerprint)
                    .nickname
                    .unwrap_or_default()
                    .into(),
            );
            update(&self.device_rows, pages::device_rows(settings, fingerprint));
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
