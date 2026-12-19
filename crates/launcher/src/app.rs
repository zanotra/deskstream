//! The launcher on Windows and macOS: the tray or menu bar icon, the window, a watch on each
//! paired device, the settings pages and the sessions it starts.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use deskstream_client::Report;
use deskstream_client::data::{self, Data};
use deskstream_client::settings::{Close, OnOpen, Settings, Theme};
use deskstream_launcher::pages::{self, Change, Outcome, Section, Target};
use deskstream_launcher::rows::{self, Action, HostEntry};
use deskstream_launcher::setup::{self, AfterPermissions, AfterRole, SetupPurpose, StartupRoute};
use deskstream_launcher::state::{Format, Remembered, Store};
use deskstream_launcher::ui::{
    self, HostRow, Launcher, Motion, Page, PairedClientRow, SettingRow, SetupStep, Tray, TrayHost,
};
use deskstream_launcher::update;
use deskstream_launcher::watch::watch;
use deskstream_net::identity::{Fingerprint, Identity};
use deskstream_net::store::KnownHost;
use deskstream_net::{NetError, Pin};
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
    let force_open = app.force_open_on_start;
    let window = app.window.clone_strong();
    let tray = app.tray.clone_strong();
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    wire(&window, &tray);
    with_app(App::retell);

    // Starting deskstream again while it waits in the tray opens it as a start would.
    instance.listen(|| {
        post(|app| {
            app.open();
            if app.window.get_page() == Page::Hosts && app.reload() {
                app.connect_on_open();
            }
        });
    })?;
    let retell = slint::Timer::default();
    retell.start(slint::TimerMode::Repeated, RETELL, || with_app(App::retell));
    if !options.background || force_open {
        with_app(|app| {
            app.open();
            if app.window.get_page() == Page::Hosts {
                app.connect_on_open();
            }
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

fn wire(window: &Launcher, tray: &Tray) {
    window.on_act(|index| with_app(move |app| app.act(index)));
    window.on_forget(|index| with_app(move |app| app.forget(index)));
    window.on_pair(|address, pin| with_app(move |app| app.pair(&address, &pin)));
    window.on_dismiss_notice(|| with_app(|app| app.window.set_notice("".into())));
    window.on_open_section(|index| with_app(move |app| app.open_section(index)));
    window.on_open_device_settings(|index| with_app(move |app| app.open_device(index)));
    window.on_open_host(|| with_app(|app| app.open_host(None)));
    window.on_open_permissions(|| {
        with_app(|app| app.open_setup_permissions(SetupPurpose::HostPermissions));
    });
    window.on_host_toggled(|on| with_app(move |app| app.toggle_host(on)));
    window.on_host_pair(|| with_app(App::host_pair));
    window.on_host_cancel_pair(|| with_app(App::host_cancel_pair));
    window.on_host_disconnect(|| with_app(App::host_disconnect));
    window.on_host_copy_address(|| with_app(App::host_copy_address));
    window.on_host_client_clipboard(|index, on| {
        with_app(move |app| app.host_client_clipboard(index, on));
    });
    window.on_host_client_unpair(|index| with_app(move |app| app.host_client_unpair(index)));
    window.on_host_name_entered(|name| with_app(move |app| app.host_rename(&name)));
    window.on_setup_choose_role(|share| with_app(move |app| app.setup_choose_role(share)));
    window.on_setup_open_screen_recording(|| with_app(App::setup_open_screen_recording));
    window.on_setup_open_accessibility(|| with_app(App::setup_open_accessibility));
    window.on_setup_permissions_continue(|| with_app(App::setup_permissions_continue));
    window.on_setup_permissions_back(|| with_app(App::setup_permissions_back));
    window.on_setup_skip_hosting(|| with_app(App::setup_skip_hosting));
    window.on_setup_done(|| with_app(App::setup_done));
    window.on_setting_toggled(|id, on| {
        with_app(move |app| app.change(&id, Change::Toggled(on)));
    });
    window.on_setting_chosen(|id, index| {
        with_app(move |app| app.change(&id, Change::Chosen(index)));
    });
    window.on_setting_entered(|id, text| {
        with_app(move |app| app.change(&id, Change::Entered(text.into())));
    });
    window.on_setting_typed(|id, text| {
        with_app(move |app| app.typed = Some((id.into(), text.into())));
    });
    // A page with a field still being typed in was left: what was typed counts.
    window.on_left_page(|| {
        with_app(|app| {
            if let Some((id, text)) = app.typed.take() {
                app.change(&id, Change::Entered(text));
            }
        });
    });
    window.on_setting_reset(|id| with_app(move |app| app.change(&id, Change::Reset)));
    window.on_nickname_entered(|nickname| with_app(move |app| app.rename(&nickname)));
    window.on_open_settings(|| with_app(App::open_settings));
    window.on_open_settings_file(|| with_app(App::open_settings_file));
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
            if app.settings.general.close == Close::Quit
                && app.session.is_none()
                && !app.settings.host.enabled
            {
                // Only fails when the loop has already stopped.
                let _ = slint::quit_event_loop();
            } else {
                app.perms_timer.stop();
                frame::hide_app();
            }
        });
        slint::CloseRequestResponse::HideWindow
    });
    tray.on_open(|| with_app(App::open));
    tray.on_open_host(|| {
        with_app(|app| {
            app.open();
            app.open_host(Some(Page::Hosts));
        });
    });
    tray.on_pair_host(|| {
        with_app(|app| {
            app.open();
            app.open_host(Some(Page::Hosts));
            app.host_pair();
        });
    });
    tray.on_act(|index| with_app(move |app| app.act(index)));
    tray.on_quit(|| {
        // Only fails when the loop has already stopped, which is what quitting asks for.
        let _ = slint::quit_event_loop();
    });
}

fn with_app(f: impl FnOnce(&mut App) + 'static) {
    APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut app) => {
            if let Some(app) = app.as_mut() {
                f(app);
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

struct Session {
    /// None once Disconnect was sent, while the session ends.
    disconnect: Option<session::Disconnect>,
}

struct App {
    window: Launcher,
    tray: Tray,
    data: Data,
    /// The data directory given on the command line, which the sign-in entry passes on.
    data_dir: Option<PathBuf>,
    identity: Arc<Identity>,
    /// Declared before `runtime` so the in-app host shuts down while the runtime is still live.
    host: HostController,
    runtime: tokio::runtime::Runtime,
    store: Store,
    remembered: Remembered,
    /// False when the launcher's file could not be read. Saving then waits for something the
    /// person does, so a file they might still repair isn't replaced behind their back.
    remembered_read: bool,
    /// As last read from the settings file, which sessions read too.
    settings: Settings,
    /// What the OS and host runtime keep for the settings pages.
    system: pages::System,
    /// The section page open, and the device whose page is open.
    section: Section,
    device: Option<Fingerprint>,
    /// The address to connect to once it answers, as the launcher opened.
    connect_when_seen: Option<String>,
    /// A settings field typed in and not yet applied: its row and text.
    typed: Option<(String, String)>,
    hosts: Vec<Watched>,
    next_id: u64,
    /// The session running from here. One at a time: each takes the whole screen.
    session: Option<Session>,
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
    setup_purpose: SetupPurpose,
    /// True when macOS restarted deskstream to resume the Permissions step, opening the window
    /// even if `--background` was passed.
    force_open_on_start: bool,
}

/// A paired device and the task watching it, which stops when this is dropped.
struct Watched {
    id: u64,
    entry: HostEntry,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl App {
    fn new(data: Data, data_dir: Option<PathBuf>, settings: Result<Settings>) -> Result<Self> {
        let identity = Arc::new(data.identity()?);
        let known = data.known_hosts()?;
        let store = Store::new(data.dir());
        let window = Launcher::new().context("could not create the window")?;
        let tray = Tray::new().context("could not create the tray icon")?;
        let mut settings = settings.unwrap_or_else(|error| {
            tracing::error!("{error:#}");
            window.set_notice(
                rows::capitalized(&format!(
                    "{error:#}; fix or delete it, as sessions do not start until then"
                ))
                .into(),
            );
            Settings::default()
        });
        let (startup_route, migrated) = setup::startup_route(
            &mut settings,
            cfg!(target_os = "macos"),
            !known.list().is_empty(),
            deskstream_host::engine::has_existing_pairings(data_dir.as_deref()),
        );
        if migrated && let Err(error) = data.set_settings(&settings) {
            tracing::warn!("could not save migrated setup settings: {error:#}");
        }
        let loaded = store.load();
        let remembered_read = loaded.is_ok();
        let remembered = loaded.unwrap_or_else(|error| {
            tracing::error!("{error:#}");
            window.set_notice(
                rows::capitalized(&format!(
                    "{error:#}; the launcher forgot when each device was last used"
                ))
                .into(),
            );
            Remembered::default()
        });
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
        let host = HostController::default();
        window.set_host_default_name(host.default_name().into());
        window.set_is_macos(cfg!(target_os = "macos"));
        window.set_setup_device_noun(setup::device_noun(cfg!(target_os = "macos")).into());
        let mut app = Self {
            window,
            tray,
            data,
            data_dir,
            identity,
            host,
            runtime,
            store,
            remembered,
            remembered_read,
            settings,
            system: pages::System {
                start_at_sign_in: system::starts_at_sign_in(),
                mac_keep_displays: cfg!(target_os = "macos"),
                ..pages::System::default()
            },
            section: Section::General,
            device: None,
            connect_when_seen: None,
            typed: None,
            hosts: Vec::new(),
            next_id: 0,
            session: None,
            rows,
            tray_hosts,
            section_rows,
            device_rows,
            paired_clients,
            host_rows,
            pin_timer: slint::Timer::default(),
            perms_timer: slint::Timer::default(),
            setup_purpose: SetupPurpose::FirstRun,
            force_open_on_start: false,
        };
        if app.system.start_at_sign_in {
            // Keeps the entry pointing here after the launcher moves or updates.
            app.start_at_sign_in(true);
        }
        for host in known.list() {
            app.watch(host.clone());
        }
        app.sync_host();
        app.refresh_host();
        match startup_route {
            StartupRoute::Normal => {}
            StartupRoute::FirstRunRole => {
                app.setup_purpose = SetupPurpose::FirstRun;
                app.window.set_setup_first_run(true);
                app.window.set_setup_step(SetupStep::Role);
                app.window.set_page(Page::Setup);
            }
            StartupRoute::ResumeMacPermissions => {
                let purpose = if app.settings.general.setup_completed {
                    SetupPurpose::HostPermissions
                } else {
                    SetupPurpose::FirstRun
                };
                app.force_open_on_start = true;
                app.open_setup_permissions(purpose);
            }
        }
        app.apply_theme();
        Ok(app)
    }

    /// Starts watching a paired device, with what the launcher remembers of it.
    fn watch(&mut self, host: KnownHost) {
        let last_used = self.remembered.last_used(&host.address);
        let notes = self.remembered.notes(&host.address);
        let mut entry = HostEntry::new(host, last_used, notes);
        own_settings(&mut entry, &self.settings);
        let id = self.next_id;
        self.next_id += 1;
        let task = self.runtime.spawn(watch(
            Arc::clone(&self.identity),
            entry.known.clone(),
            move |observation| post(move |app| app.observe(id, observation)),
        ));
        self.hosts.push(Watched { id, entry, task });
    }

    fn observe(&mut self, id: u64, observation: rows::Observation) {
        // A watch stopped by forgetting its device may still have news on the way.
        let Some(watched) = self.hosts.iter_mut().find(|watched| watched.id == id) else {
            return;
        };
        let presence = matches!(observation, rows::Observation::Presence(_));
        watched.entry.observe(observation, SystemTime::now());
        let waited_for = presence
            && watched.entry.is_online()
            && self
                .connect_when_seen
                .as_deref()
                .is_some_and(|address| address.eq_ignore_ascii_case(&watched.entry.known.address));
        // Kept so the card draws the right machine before it answers on the next start.
        if presence
            && self
                .remembered
                .saw_machine(&watched.entry.known.address, watched.entry.machine)
            && self.remembered_read
        {
            self.save();
        }
        self.retell();
        if waited_for && let Some(index) = self.hosts.iter().position(|watched| watched.id == id) {
            self.connect_when_seen = None;
            self.connect(i32::try_from(index).unwrap_or(-1));
        }
    }

    /// Brings the window and every device's card up to date.
    fn retell(&mut self) {
        let now = SystemTime::now();
        let busy = self.session.is_some();
        let rows = self
            .hosts
            .iter()
            .map(|watched| {
                let mut row = watched.entry.row(now);
                row.can_act &= self.may(watched.entry.action());
                row
            })
            .collect();
        update(&self.rows, rows);
        let tray_hosts = self
            .hosts
            .iter()
            .map(|watched| {
                let action = watched.entry.action();
                TrayHost {
                    title: watched.entry.tray_title().into(),
                    enabled: matches!(action, Some(Action::Connect | Action::Disconnect))
                        && self.may(action),
                }
            })
            .collect();
        update(&self.tray_hosts, tray_hosts);
        self.tray.set_busy(busy);
    }

    fn open(&mut self) {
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
        self.refresh_host();
        self.update_perms_timer();
        self.apply_theme();
    }

    /// Connects to the device used last, now or once it answers, when the settings say to.
    fn connect_on_open(&mut self) {
        self.connect_when_seen = None;
        if self.settings.general.on_open != OnOpen::ConnectLast || self.session.is_some() {
            return;
        }
        let Some(address) = self.remembered.last_address().map(str::to_owned) else {
            return;
        };
        let ready = self.hosts.iter().position(|watched| {
            watched.entry.known.address.eq_ignore_ascii_case(&address)
                && watched.entry.action() == Some(Action::Connect)
                && watched.entry.is_online()
        });
        match ready {
            Some(index) => self.connect(i32::try_from(index).unwrap_or(-1)),
            None => self.connect_when_seen = Some(address),
        }
    }

    /// Light or dark as the settings say, or as Windows' apps are.
    fn apply_theme(&mut self) {
        let theme = self.settings.general.theme;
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

    fn open_settings(&mut self) {
        self.window.set_page(Page::Settings);
        self.window.set_page_notice("".into());
        self.system.start_at_sign_in = system::starts_at_sign_in();
        self.reload();
        self.show_settings();
    }

    fn open_section(&mut self, index: i32) {
        let Some(section) = usize::try_from(index)
            .ok()
            .and_then(|index| Section::ALL.get(index))
        else {
            return;
        };
        if *section == Section::Host {
            self.open_host(Some(Page::Settings));
            return;
        }
        self.section = *section;
        if self.section == Section::Sound {
            self.list_sound_devices();
        }
        self.window.set_section_title(section.title().into());
        self.window.set_section_purpose(section.purpose().into());
        self.window.set_page_notice("".into());
        self.window.set_open_select("".into());
        self.reload();
        self.show_settings();
        self.window.set_page(Page::Section);
    }

    fn open_host(&mut self, return_to: Option<Page>) {
        // Clicking the amber Permissions pill on Home jumps straight to the guided checklist.
        if return_to.is_none()
            && self.settings.host.enabled
            && deskstream_host::engine::permissions_missing()
        {
            self.window.set_host_return_page(Page::Hosts);
            self.open_setup_permissions(SetupPurpose::HostPermissions);
            return;
        }
        if let Some(page) = return_to {
            self.window.set_host_return_page(page);
        }
        self.window.set_host_notice("".into());
        self.window.set_confirming_unpair(-1);
        self.window.set_open_select("".into());
        self.reload();
        self.sync_host();
        self.refresh_host();
        self.window.set_page(Page::Host);
    }

    fn toggle_host(&mut self, on: bool) {
        if on && deskstream_host::engine::permissions_missing() {
            self.open_setup_permissions(SetupPurpose::HostPermissions);
            return;
        }
        if !self.reload() {
            self.refresh_host();
            return;
        }
        let mut settings = self.settings.clone();
        settings.host.enabled = on;
        settings.general.setup_completed = true;
        settings.general.resume_mac_permissions = false;
        self.save_settings(settings);
    }

    fn open_setup_permissions(&mut self, purpose: SetupPurpose) {
        self.setup_purpose = purpose;
        self.window
            .set_setup_first_run(purpose == SetupPurpose::FirstRun);
        self.window.set_setup_step(SetupStep::Permissions);
        self.window.set_page(Page::Setup);
        self.refresh_permissions();
        self.update_perms_timer();
    }

    fn refresh_permissions(&mut self) {
        let perms = deskstream_host::engine::mac_permissions();
        self.window
            .set_perm_screen_recording(perms.screen_recording);
        self.window.set_perm_accessibility(perms.accessibility);
        self.window.set_perm_blackhole(perms.blackhole);
    }

    fn update_perms_timer(&mut self) {
        let polling = self.window.get_page() == Page::Setup
            && self.window.get_setup_step() == SetupStep::Permissions;
        if polling {
            if !self.perms_timer.running() {
                self.perms_timer
                    .start(slint::TimerMode::Repeated, PERMS_POLL, || {
                        with_app(|app| {
                            app.refresh_permissions();
                            app.refresh_host();
                        });
                    });
            }
        } else if self.perms_timer.running() {
            self.perms_timer.stop();
        }
    }

    fn setup_choose_role(&mut self, share: bool) {
        let perms = deskstream_host::engine::mac_permissions();
        match setup::choose_role(share, cfg!(target_os = "macos"), perms) {
            AfterRole::DoneClientOnly => {
                let mut settings = self.settings.clone();
                settings.host.enabled = false;
                settings.general.setup_completed = true;
                settings.general.resume_mac_permissions = false;
                self.save_settings(settings);
                self.window.set_page(Page::Hosts);
                self.update_perms_timer();
            }
            AfterRole::AskPermissions => {
                self.open_setup_permissions(SetupPurpose::FirstRun);
            }
            AfterRole::EnableAndShowReady => {
                self.enter_setup_ready();
            }
        }
    }

    fn setup_open_screen_recording(&mut self) {
        // Persist resume flag before opening System Settings so macOS's Quit & Reopen lands
        // right back on this permissions step.
        let mut settings = self.settings.clone();
        settings.general.resume_mac_permissions = true;
        self.save_settings(settings);
        deskstream_host::engine::open_screen_recording_settings();
        self.refresh_permissions();
    }

    fn setup_open_accessibility(&mut self) {
        deskstream_host::engine::open_accessibility_settings();
        self.refresh_permissions();
    }

    fn setup_permissions_continue(&mut self) {
        self.refresh_permissions();
        if deskstream_host::engine::permissions_missing() {
            return;
        }
        match setup::continue_after_permissions(self.setup_purpose) {
            AfterPermissions::EnableAndShowReady => self.enter_setup_ready(),
            AfterPermissions::EnableAndReturnHost => {
                let mut settings = self.settings.clone();
                settings.host.enabled = true;
                settings.general.setup_completed = true;
                settings.general.resume_mac_permissions = false;
                self.save_settings(settings);
                self.window.set_page(Page::Host);
                self.update_perms_timer();
            }
        }
    }

    fn setup_permissions_back(&mut self) {
        match self.setup_purpose {
            SetupPurpose::FirstRun => {
                self.window.set_setup_step(SetupStep::Role);
            }
            SetupPurpose::HostPermissions => {
                if self.settings.general.resume_mac_permissions {
                    let mut settings = self.settings.clone();
                    settings.general.resume_mac_permissions = false;
                    self.save_settings(settings);
                }
                self.window.set_page(Page::Host);
            }
        }
        self.update_perms_timer();
    }

    fn setup_skip_hosting(&mut self) {
        let mut settings = self.settings.clone();
        settings.general.resume_mac_permissions = false;
        if self.setup_purpose == SetupPurpose::FirstRun {
            settings.host.enabled = false;
            settings.general.setup_completed = true;
            self.save_settings(settings);
            self.window.set_page(Page::Hosts);
        } else {
            self.save_settings(settings);
            self.window.set_page(Page::Host);
        }
        self.update_perms_timer();
    }

    fn enter_setup_ready(&mut self) {
        let mut settings = self.settings.clone();
        settings.host.enabled = true;
        settings.general.resume_mac_permissions = false;
        self.save_settings(settings);
        let _ = self.host.open_pairing();
        self.refresh_host();
        self.window.set_setup_step(SetupStep::Ready);
        self.window.set_page(Page::Setup);
        self.update_perms_timer();
    }

    fn setup_done(&mut self) {
        let mut settings = self.settings.clone();
        settings.general.setup_completed = true;
        settings.general.resume_mac_permissions = false;
        self.save_settings(settings);
        self.window.set_page(Page::Hosts);
        self.update_perms_timer();
    }

    fn host_pair(&mut self) {
        if !self.host.open_pairing() {
            self.window
                .set_host_notice("Turn hosting on before pairing a device.".into());
            return;
        }
        self.refresh_host();
    }

    fn host_cancel_pair(&mut self) {
        self.host.cancel_pairing();
        self.refresh_host();
    }

    fn host_disconnect(&mut self) {
        self.host.disconnect();
    }

    fn host_copy_address(&mut self) {
        let address = self.host.address(&self.settings);
        if let Err(error) = system::copy_text(&address) {
            self.failed(&error);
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

    fn host_client_clipboard(&mut self, index: i32, share: bool) {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        if let Err(error) = self
            .host
            .set_clipboard(self.data_dir.as_deref(), index, share)
        {
            self.failed(&error);
        }
        self.refresh_host();
    }

    fn host_client_unpair(&mut self, index: i32) {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let Some((name, fingerprint)) = self
            .host
            .paired_client(index)
            .map(|client| (client.name.clone(), client.fingerprint))
        else {
            return;
        };
        if self.hosts.iter().any(|watched| {
            watched.entry.known.fingerprint == fingerprint && watched.entry.session_here
        }) {
            self.tell(format!("End the session with {name} before unpairing it."));
            return;
        }
        if let Err(error) = self
            .host
            .unpair_fingerprint(self.data_dir.as_deref(), fingerprint)
        {
            self.failed(&error);
            self.refresh_host();
            return;
        }
        // Unified unpair: also remove outgoing entries and per-device settings for this device.
        let outgoing_error = match self
            .data
            .known_hosts()
            .and_then(|mut known| Ok(known.remove_by_fingerprint(fingerprint)?))
        {
            Ok(removed_addresses) => {
                if !removed_addresses.is_empty() {
                    for address in &removed_addresses {
                        self.remembered.forget(address);
                    }
                    self.save();
                }
                None
            }
            Err(error) => Some(error),
        };
        self.hosts
            .retain(|watched| watched.entry.known.fingerprint != fingerprint);
        if self.device == Some(fingerprint) {
            self.device = None;
        }
        if self.reload() {
            let mut settings = self.settings.clone();
            if settings.devices.remove(&fingerprint).is_some() {
                self.save_settings(settings);
            }
        }
        self.window.set_selected(-1);
        self.window.set_confirming_forget(false);
        self.retell();
        self.refresh_host();
        if let Some(error) = outgoing_error {
            self.failed(&error);
        }
    }

    fn host_rename(&mut self, name: &str) {
        if self.reload() {
            let mut settings = self.settings.clone();
            if pages::host_rename(&mut settings, name) == Outcome::Changed {
                self.save_settings(settings);
                return;
            }
        }
        self.refresh_host();
    }

    fn sync_host(&mut self) {
        self.host.sync(
            self.data_dir.as_deref(),
            &self.settings,
            self.runtime.handle(),
            || post(App::refresh_host),
        );
    }

    fn refresh_host(&mut self) {
        self.refresh_permissions();
        let (state, paired, newly_paired) =
            self.host.snapshot(self.data_dir.as_deref(), &self.settings);
        if let Some(host) = newly_paired {
            self.record_mutual_host(host);
        }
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
            self.settings
                .host
                .name
                .as_deref()
                .unwrap_or_default()
                .into(),
        );
        update(&self.paired_clients, paired);
        update(
            &self.host_rows,
            pages::host_rows(&self.settings, self.system.mac_keep_displays),
        );
        self.tray.set_host_status(state.tray_status().into());
        self.tray.set_host_running(state.running);
        self.system.host_summary = state.settings_summary();
        self.window
            .set_sections(ModelRc::from(Rc::new(VecModel::from(pages::links(
                &self.settings,
                &self.system,
            )))));
        if self.host.has_active_pin() {
            if !self.pin_timer.running() {
                self.pin_timer
                    .start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
                        with_app(App::refresh_host)
                    });
            }
        } else if self.pin_timer.running() {
            self.pin_timer.stop();
        }
    }

    fn open_device(&mut self, index: i32) {
        let Some(entry) = usize::try_from(index)
            .ok()
            .and_then(|index| self.hosts.get(index))
            .map(|watched| &watched.entry)
        else {
            return;
        };
        let fingerprint = entry.known.fingerprint;
        self.device = Some(fingerprint);
        self.window.set_device_name(entry.given_name().into());
        self.window.set_device_purpose(
            format!(
                "{} at {}. What you set here replaces Settings for this device only; the arrow \
                 puts one back.",
                entry.given_name(),
                entry.known.address
            )
            .into(),
        );
        self.window.set_page_notice("".into());
        self.window.set_open_select("".into());
        self.window.set_confirming_forget(false);
        self.reload();
        self.show_settings();
        self.window.set_page(Page::Device);
    }

    fn list_sound_devices(&mut self) {
        match deskstream_client::sound_devices() {
            Ok((speakers, microphones)) => {
                self.system.speakers = speakers;
                self.system.microphones = microphones;
            }
            Err(error) => tracing::warn!("could not list the sound devices: {error:#}"),
        }
    }

    /// Reads the settings file again, which the person or the command line may have changed.
    /// Says so and keeps what it had when the file cannot be read.
    fn reload(&mut self) -> bool {
        match self.data.settings() {
            Ok(settings) => {
                self.settings = settings;
                true
            }
            Err(error) => {
                self.failed(&error);
                false
            }
        }
    }

    /// Shows the settings on every page that shows any.
    fn show_settings(&mut self) {
        self.window
            .set_sections(ModelRc::from(Rc::new(VecModel::from(pages::links(
                &self.settings,
                &self.system,
            )))));
        update(
            &self.section_rows,
            pages::rows(self.section, &self.settings, &self.system),
        );
        if let Some(fingerprint) = self.device {
            let name = self.window.get_device_name();
            let title = self.settings.display_name(fingerprint, &name).to_owned();
            self.window.set_device_title(title.into());
            self.window.set_device_nickname(
                self.settings
                    .device(fingerprint)
                    .nickname
                    .unwrap_or_default()
                    .into(),
            );
            update(
                &self.device_rows,
                pages::device_rows(&self.settings, fingerprint),
            );
        }
        for watched in &mut self.hosts {
            own_settings(&mut watched.entry, &self.settings);
        }
        // Turning the setting off stops a wait for the last device.
        if self.settings.general.on_open != OnOpen::ConnectLast {
            self.connect_when_seen = None;
        }
        self.apply_theme();
        self.retell();
    }

    /// A change on a settings page: to every device's settings, or to the open device's.
    fn change(&mut self, id: &str, change: Change) {
        // Any change, an entry included, supersedes what was typed and not entered.
        self.typed = None;
        if !self.reload() {
            self.show_settings();
            return;
        }
        // From the row rather than the page, which an edit applied on leaving it has left.
        let target = match self.device {
            Some(fingerprint) if pages::is_device_row(id) => Target::Device(fingerprint),
            _ => Target::Every,
        };
        let mut settings = self.settings.clone();
        match pages::apply(&mut settings, &self.system, target, id, change) {
            Ok(Outcome::Changed) => self.save_settings(settings),
            Ok(Outcome::StartAtSignIn(enabled)) => self.start_at_sign_in(enabled),
            Ok(Outcome::Unchanged) => {}
            Err(reason) => {
                tracing::info!("the setting {id} was not changed: {reason}");
                self.tell(reason);
            }
        }
        self.show_settings();
    }

    fn rename(&mut self, nickname: &str) {
        let Some(fingerprint) = self.device else {
            return;
        };
        if self.reload() {
            let mut settings = self.settings.clone();
            if pages::rename(&mut settings, fingerprint, nickname) == Outcome::Changed {
                self.save_settings(settings);
            }
        }
        self.show_settings();
    }

    /// Keeps `settings` once they are saved, so what the pages show is what sessions read.
    fn save_settings(&mut self, settings: Settings) {
        match self.data.set_settings(&settings) {
            Ok(()) => {
                self.settings = settings;
                self.window.set_page_notice("".into());
                self.window.set_host_notice("".into());
                self.sync_host();
                self.refresh_host();
            }
            Err(error) => self.failed(&error),
        }
    }

    fn open_settings_file(&mut self) {
        let path = self.data.settings_path();
        if let Err(error) = system::open_file(&path) {
            self.failed(&error);
        }
    }

    fn failed(&mut self, error: &anyhow::Error) {
        tracing::warn!("{error:#}");
        self.tell(rows::capitalized(&format!("{error:#}")));
    }

    /// Shows `text` on the settings page open, or over the list from anywhere else.
    fn tell(&mut self, text: String) {
        match self.window.get_page() {
            Page::Settings | Page::Section | Page::Device => {
                self.window.set_page_notice(text.into());
            }
            Page::Host => self.window.set_host_notice(text.into()),
            Page::Hosts | Page::Pair | Page::Setup => self.say(text),
        }
    }

    fn say(&mut self, notice: String) {
        tracing::info!("{notice}");
        self.window.set_notice(notice.into());
        self.window.set_page(Page::Hosts);
        self.open();
    }

    fn save(&mut self) {
        // Until the settings file exists, launcher.json still holds the stats setting it carries
        // over, which writing this would drop.
        if !self.data.settings_path().exists() {
            return;
        }
        if let Err(error) = self.store.save(&self.remembered) {
            self.say(rows::capitalized(&format!("{error:#}")));
        }
    }

    fn start_at_sign_in(&mut self, enabled: bool) {
        if let Err(error) = system::start_at_sign_in(enabled, self.data_dir.as_deref()) {
            self.failed(&error);
        }
        self.system.start_at_sign_in = system::starts_at_sign_in();
    }

    /// Whether `action` can be taken now: while a session runs, only ending it, and only once.
    fn may(&self, action: Option<Action>) -> bool {
        match (action, &self.session) {
            (None, _) => false,
            (Some(Action::Disconnect), session) => session
                .as_ref()
                .is_some_and(|session| session.disconnect.is_some()),
            (Some(_), session) => session.is_none(),
        }
    }

    /// Does what the card's primary button offers.
    fn act(&mut self, index: i32) {
        let Some(entry) = usize::try_from(index)
            .ok()
            .and_then(|index| self.hosts.get(index))
            .map(|watched| &watched.entry)
        else {
            return;
        };
        match entry.action() {
            Some(Action::Connect) => self.connect(index),
            Some(Action::Disconnect) => self.disconnect(),
            Some(Action::PairAgain) => {
                self.window
                    .set_pair_address(entry.known.address.as_str().into());
                self.window.set_pair_pin("".into());
                self.window.set_pair_error("".into());
                self.window.set_page(Page::Pair);
            }
            None => {}
        }
    }

    fn connect(&mut self, index: i32) {
        if self.session.is_some() {
            return;
        }
        self.connect_when_seen = None;
        let Some(index) = usize::try_from(index)
            .ok()
            .filter(|index| *index < self.hosts.len())
        else {
            return;
        };
        let card = &self.hosts[index].entry;
        if card.action() != Some(Action::Connect) {
            return;
        }
        // The session connects to what is paired at the address now, which the command line may
        // have given to another device since the launcher read it.
        let (address, fingerprint) = (&card.known.address, card.known.fingerprint);
        let paired = self.data.known_hosts().map(|known| {
            known.list().iter().any(|host| {
                host.address.eq_ignore_ascii_case(address) && host.fingerprint == fingerprint
            })
        });
        match paired {
            Ok(true) => {}
            Ok(false) => {
                self.say(format!(
                    "{} was forgotten or paired again elsewhere; restart the launcher to connect.",
                    card.name()
                ));
                return;
            }
            Err(error) => {
                self.say(rows::capitalized(&format!("{error:#}")));
                return;
            }
        }
        let watched = &mut self.hosts[index];
        let now = SystemTime::now();
        let id = watched.id;
        let name = watched.entry.name().to_owned();
        let host = watched.entry.known.clone();
        watched.entry.session_here = true;
        watched.entry.last_used = Some(now);
        self.remembered.used(&host.address, now);
        self.window.set_notice("".into());
        self.save();
        let (running, disconnect) = match session::start(self.data_dir.as_deref(), &host.address) {
            Ok(started) => started,
            Err(error) => return self.ended(id, &name, Err(error)),
        };
        self.session = Some(Session {
            disconnect: Some(disconnect),
        });
        let waiting = std::thread::Builder::new()
            .name("deskstream-session".into())
            .spawn({
                let name = name.clone();
                move || {
                    let ended = running.wait();
                    post(move |app| app.ended(id, &name, ended));
                }
            });
        if let Err(error) = waiting {
            // Ending drops the session's Disconnect, so the session ends on its own too.
            self.ended(
                id,
                &name,
                Err(error).context("could not start the session's thread"),
            );
            return;
        }
        self.retell();
    }

    fn disconnect(&mut self) {
        if let Some(disconnect) = self
            .session
            .as_mut()
            .and_then(|session| session.disconnect.take())
        {
            tracing::info!("asking the session to end");
            disconnect.send();
            self.retell();
        }
    }

    fn ended(&mut self, id: u64, name: &str, ended: Result<Report>) {
        self.session = None;
        if let Some(watched) = self.hosts.iter_mut().find(|watched| watched.id == id) {
            watched.entry.session_here = false;
            if let Ok(report) = &ended {
                let format = Format::from(report.stream);
                watched.entry.last_stream = Some(format);
                self.remembered
                    .streamed(&watched.entry.known.address, format);
                self.save();
            }
        }
        self.retell();
        match ended {
            Ok(report) => {
                if let Some(summary) = report.summary {
                    tracing::info!("the session with {name} ended\n{summary}");
                }
                if let Some(reason) = report.reason {
                    self.say(format!("The session with {name} ended: {reason}."));
                }
            }
            Err(error) => self.say(rows::capitalized(&format!("{error:#}"))),
        }
    }

    fn pair(&mut self, address: &str, pin: &str) {
        let address = address.trim().to_owned();
        if address.is_empty() {
            self.window
                .set_pair_error("Enter the device's address.".into());
            return;
        }
        // The device shows the PIN in two groups of three.
        let pin: Pin = match pin.split_whitespace().collect::<String>().parse() {
            Ok(pin) => pin,
            Err(_) => {
                self.window
                    .set_pair_error("The PIN is the six digits the device shows.".into());
                return;
            }
        };
        self.window.set_pair_error("".into());
        self.window.set_pairing(true);
        let identity = Arc::clone(&self.identity);
        let local_name = self
            .settings
            .host
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(data::client_name);
        let host_port = self.settings.host.port;
        self.runtime.spawn(async move {
            let paired =
                deskstream_net::pair(&identity, &address, &local_name, Some(host_port), &pin).await;
            post(move |app| app.paired(&address, paired));
        });
    }

    fn paired(&mut self, address: &str, paired: Result<KnownHost, NetError>) {
        self.window.set_pairing(false);
        let host = match paired {
            Ok(host) => host,
            Err(error) => {
                tracing::info!("pairing with {address} failed: {error}");
                self.window
                    .set_pair_error(rows::pairing_failure(address, &error).into());
                return;
            }
        };
        if let Err(error) = self
            .data
            .known_hosts()
            .and_then(|mut known| Ok(known.add(host.clone())?))
        {
            self.window.set_pair_error(
                rows::capitalized(&format!("could not save the pairing: {error:#}")).into(),
            );
            return;
        }
        // Mutual pairing: also allow this newly paired device to connect back when hosting is on.
        let host_pair_error = self
            .host
            .add_paired(
                self.data_dir.as_deref(),
                host.name.clone(),
                host.fingerprint,
            )
            .err();
        let host_name = host.name.clone();
        // Pairing again replaces the device's old card, as it replaced its entry on disk.
        self.hosts.retain(|watched| {
            !watched
                .entry
                .known
                .address
                .eq_ignore_ascii_case(&host.address)
        });
        self.watch(host);
        self.window.set_pair_address("".into());
        self.window.set_pair_pin("".into());
        self.window.set_confirming_forget(false);
        self.window
            .set_selected(i32::try_from(self.hosts.len() - 1).unwrap_or(-1));
        self.window.set_page(Page::Hosts);
        self.retell();
        self.refresh_host();
        if let Some(error) = host_pair_error {
            tracing::warn!("could not save incoming pairing for {host_name}: {error:#}");
            self.say(format!(
                "Paired with {host_name}, but could not allow it to connect back: {error:#}."
            ));
        }
    }

    /// Saves a device that just paired with our in-app host into the local Home list so both
    /// directions are paired without a second PIN.
    fn record_mutual_host(&mut self, host: KnownHost) {
        if let Err(error) = self
            .data
            .known_hosts()
            .and_then(|mut known| Ok(known.upsert_peer(host.clone())?))
        {
            tracing::warn!(
                "could not save mutual pairing for {} ({}): {error:#}",
                host.name,
                host.address
            );
            self.tell(format!(
                "Paired with {}, but could not add it to your device list: {error:#}.",
                host.name
            ));
            return;
        }
        self.hosts.retain(|watched| {
            !watched
                .entry
                .known
                .address
                .eq_ignore_ascii_case(&host.address)
                && watched.entry.known.fingerprint != host.fingerprint
        });
        self.watch(host);
        self.retell();
    }

    fn forget(&mut self, index: i32) {
        let Some(index) = usize::try_from(index)
            .ok()
            .filter(|index| *index < self.hosts.len())
        else {
            return;
        };
        let entry = &self.hosts[index].entry;
        let name = entry.name().to_owned();
        let address = entry.known.address.clone();
        if entry.session_here {
            self.say(format!("End the session with {name} before forgetting it."));
            return;
        }
        let fingerprint = entry.known.fingerprint;
        // The file, not the cards, says whether it is still paired at another address: the
        // command line may have paired it since the launcher read it.
        let paired_elsewhere = self.data.known_hosts().and_then(|mut known| {
            known.remove(&address)?;
            Ok(known
                .list()
                .iter()
                .any(|host| host.fingerprint == fingerprint))
        });
        let paired_elsewhere = match paired_elsewhere {
            Ok(paired_elsewhere) => paired_elsewhere,
            Err(error) => {
                self.say(rows::capitalized(&format!(
                    "could not forget {name}: {error:#}"
                )));
                return;
            }
        };
        self.hosts.remove(index);
        self.remembered.forget(&address);
        self.save();
        // Unified forget: once no other address remains for this device, also unpair it as an
        // incoming client and remove its per-device settings.
        if !paired_elsewhere {
            let unpair_error = self
                .host
                .unpair_fingerprint(self.data_dir.as_deref(), fingerprint)
                .err();
            if self.reload() {
                let mut settings = self.settings.clone();
                if settings.devices.remove(&fingerprint).is_some() {
                    self.save_settings(settings);
                }
            }
            self.refresh_host();
            if let Some(error) = unpair_error {
                self.failed(&error);
            }
        }
        self.window.set_selected(-1);
        self.window.set_confirming_forget(false);
        self.retell();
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

/// Gives a device's card its nickname and the settings it has of its own.
fn own_settings(entry: &mut HostEntry, settings: &Settings) {
    let fingerprint = entry.known.fingerprint;
    entry.nickname = settings.device(fingerprint).nickname;
    entry.overrides = pages::overrides(settings, fingerprint);
}
