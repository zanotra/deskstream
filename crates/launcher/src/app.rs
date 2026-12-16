//! The launcher on Windows: the tray icon, the window, a watch on each paired Mac and the
//! sessions it starts.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use macstream_client::Report;
use macstream_client::data::{self, Data};
use macstream_launcher::rows::{self, Action, HostEntry};
use macstream_launcher::state::{Format, Remembered, Store};
use macstream_launcher::ui::{HostRow, Launcher, Motion, Page, Tray, TrayHost};
use macstream_launcher::watch::watch;
use macstream_net::identity::Identity;
use macstream_net::store::KnownHost;
use macstream_net::{NetError, Pin};
use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::session;
use crate::system::{self, Instance};

/// How often "Last seen" and "Last used" catch up while nothing else changes.
const RETELL: Duration = Duration::from_secs(30);

thread_local! {
    // Lives on the event loop's thread; work from other threads reaches it through `post`.
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// The launcher's command line.
#[derive(clap::Parser)]
#[command(
    name = "macstream-launcher",
    version,
    about = "Lists your Macs and connects to them"
)]
pub struct Options {
    /// Wait in the tray instead of opening the window, as at sign-in.
    #[arg(long)]
    background: bool,
    /// Where to keep this PC's identity and paired Macs, instead of the per-user default.
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,
}

pub fn run(mut options: Options) -> Result<()> {
    let Some(instance) = Instance::claim()? else {
        return Ok(());
    };
    // Absolute, so the sign-in entry finds the same place from any working directory.
    options.data_dir = options
        .data_dir
        .map(std::path::absolute)
        .transpose()
        .context("could not resolve the data directory")?;
    let data = Data::open(options.data_dir.clone())?;
    log_to(&data)?;
    tracing::info!(
        "macstream-launcher {} keeps its data in {}",
        env!("CARGO_PKG_VERSION"),
        data.dir().display()
    );
    slint::BackendSelector::new()
        .backend_name("winit".into())
        // Dark from the first frame, so the title bar never flashes white.
        .with_winit_window_attributes_hook(|attributes| {
            attributes.with_theme(Some(winit::window::Theme::Dark))
        })
        .select()
        .context("could not start the window system")?;

    let app = App::new(data, options.data_dir)?;
    let window = app.window.clone_strong();
    let tray = app.tray.clone_strong();
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    wire(&window, &tray);
    with_app(App::retell);

    instance.listen(|| post(App::open))?;
    let retell = slint::Timer::default();
    retell.start(slint::TimerMode::Repeated, RETELL, || with_app(App::retell));
    if !options.background {
        with_app(App::open);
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
    window.on_share_clipboard_changed(|index, on| {
        with_app(move |app| app.share_clipboard(index, on));
    });
    window.on_pair(|address, pin| with_app(move |app| app.pair(&address, &pin)));
    window.on_dismiss_notice(|| with_app(|app| app.window.set_notice("".into())));
    window.on_show_stats_changed(|show| {
        with_app(move |app| {
            app.remembered.show_stats = show;
            app.save();
        });
    });
    window.on_start_at_sign_in_changed(|enabled| {
        with_app(move |app| app.start_at_sign_in(enabled));
    });
    tray.on_open(|| with_app(App::open));
    tray.on_connect(|index| with_app(move |app| app.connect(index)));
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

struct App {
    window: Launcher,
    tray: Tray,
    data: Data,
    /// The data directory given on the command line, which the sign-in entry passes on.
    data_dir: Option<PathBuf>,
    identity: Arc<Identity>,
    runtime: tokio::runtime::Runtime,
    store: Store,
    remembered: Remembered,
    /// False when the settings file could not be read. Saving then waits for something the
    /// person does, so a file they might still repair isn't replaced behind their back.
    settings_read: bool,
    hosts: Vec<Watched>,
    next_id: u64,
    /// The Mac with a session running from here. One at a time: each takes the whole screen.
    session: Option<u64>,
    rows: Rc<VecModel<HostRow>>,
    tray_hosts: Rc<VecModel<TrayHost>>,
}

/// A paired Mac and the task watching it, which stops when this is dropped.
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
    fn new(data: Data, data_dir: Option<PathBuf>) -> Result<Self> {
        let identity = Arc::new(data.identity()?);
        let known = data.known_hosts()?;
        let store = Store::new(data.dir());
        let window = Launcher::new().context("could not create the window")?;
        let tray = Tray::new().context("could not create the tray icon")?;
        let loaded = store.load();
        let settings_read = loaded.is_ok();
        let remembered = loaded.unwrap_or_else(|error| {
            tracing::error!("{error:#}");
            window.set_notice(
                rows::capitalized(&format!("{error:#}; settings are back to their defaults"))
                    .into(),
            );
            Remembered::default()
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("macstream-watch")
            .enable_all()
            .build()
            .context("could not start the network runtime")?;
        let rows = Rc::new(VecModel::default());
        let tray_hosts = Rc::new(VecModel::default());
        window.set_hosts(ModelRc::from(Rc::clone(&rows)));
        window.set_show_stats(remembered.show_stats);
        window.set_start_at_sign_in(system::starts_at_sign_in());
        window.set_version(env!("CARGO_PKG_VERSION").into());
        // A tray utility: maximizing would only stretch the cards across the screen. Slint turns
        // the button back on for each resizable window it creates, after any creation hook, so
        // it comes off once the window exists and starts receiving events.
        window.window().on_winit_window_event(|window, _| {
            let maximize = winit::window::WindowButtons::MAXIMIZE;
            window.with_winit_window(|window| {
                let buttons = window.enabled_buttons();
                if buttons.contains(maximize) {
                    window.set_enabled_buttons(buttons - maximize);
                }
            });
            slint::winit_030::EventResult::Propagate
        });
        // The backend sizes a new window to its content, which is short while the list is empty.
        window
            .window()
            .set_size(slint::LogicalSize::new(420.0, 600.0));
        tray.set_hosts(ModelRc::from(Rc::clone(&tray_hosts)));
        window.set_window_icon(tray.get_app_icon());
        let mut app = Self {
            window,
            tray,
            data,
            data_dir,
            identity,
            runtime,
            store,
            remembered,
            settings_read,
            hosts: Vec::new(),
            next_id: 0,
            session: None,
            rows,
            tray_hosts,
        };
        if app.window.get_start_at_sign_in() {
            // Keeps the entry pointing here after the launcher moves or updates.
            app.start_at_sign_in(true);
        }
        for host in known.list() {
            app.watch(host.clone());
        }
        Ok(app)
    }

    /// Starts watching a paired Mac, with what the launcher remembers of it.
    fn watch(&mut self, host: KnownHost) {
        let last_used = self.remembered.last_used(&host.address);
        let notes = self.remembered.notes(&host.address);
        let entry = HostEntry::new(host, last_used, notes);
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
        // A watch stopped by forgetting its Mac may still have news on the way.
        let Some(watched) = self.hosts.iter_mut().find(|watched| watched.id == id) else {
            return;
        };
        let presence = matches!(observation, rows::Observation::Presence(_));
        watched.entry.observe(observation, SystemTime::now());
        // Kept so the card draws the right Mac before it answers on the next start.
        if presence
            && self
                .remembered
                .saw_machine(&watched.entry.known.address, watched.entry.machine)
            && self.settings_read
        {
            self.save();
        }
        self.retell();
    }

    /// Brings the window and every Mac's card up to date.
    fn retell(&mut self) {
        let now = SystemTime::now();
        let busy = self.session.is_some();
        let rows = self
            .hosts
            .iter()
            .map(|watched| {
                let mut row = watched.entry.row(now);
                row.can_act &= !busy;
                row
            })
            .collect();
        update(&self.rows, rows);
        let tray_hosts = self
            .hosts
            .iter()
            .map(|watched| TrayHost {
                title: watched.entry.tray_title().into(),
                enabled: !busy && watched.entry.action() == Some(Action::Connect),
            })
            .collect();
        update(&self.tray_hosts, tray_hosts);
        self.tray.set_busy(busy);
        let online = self
            .hosts
            .iter()
            .filter(|watched| watched.entry.is_online())
            .count();
        self.window
            .set_online(i32::try_from(online).unwrap_or(i32::MAX));
    }

    fn open(&mut self) {
        // Read on each opening, so a change in Settings applies without a restart.
        let motion = self.window.global::<Motion>();
        motion.set_reduced(!system::animates());
        motion.set_double_click(system::double_click_time());
        if let Err(error) = self.window.show() {
            tracing::error!("could not show the window: {error}");
            return;
        }
        self.window.window().with_winit_window(|window| {
            window.set_minimized(false);
            window.focus_window();
        });
    }

    fn say(&mut self, notice: String) {
        tracing::info!("{notice}");
        self.window.set_notice(notice.into());
        self.window.set_page(Page::Hosts);
        self.open();
    }

    fn save(&mut self) {
        if let Err(error) = self.store.save(&self.remembered) {
            self.say(rows::capitalized(&format!("{error:#}")));
        }
    }

    fn start_at_sign_in(&mut self, enabled: bool) {
        if let Err(error) = system::start_at_sign_in(enabled, self.data_dir.as_deref()) {
            self.window
                .set_start_at_sign_in(system::starts_at_sign_in());
            self.say(rows::capitalized(&format!("{error:#}")));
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
        let Some(index) = usize::try_from(index)
            .ok()
            .filter(|index| *index < self.hosts.len())
        else {
            return;
        };
        if self.hosts[index].entry.action() != Some(Action::Connect) {
            return;
        }
        // As saved now: the command line may have changed it while the launcher ran.
        let card = &self.hosts[index].entry;
        let (address, fingerprint, name) = (
            card.known.address.clone(),
            card.known.fingerprint,
            card.name().to_owned(),
        );
        let stored = self.data.known_hosts().map(|known| {
            known
                .list()
                .iter()
                .find(|host| {
                    host.address.eq_ignore_ascii_case(&address) && host.fingerprint == fingerprint
                })
                .map(|host| host.share_clipboard)
        });
        let share_clipboard = match stored {
            Ok(Some(share_clipboard)) => share_clipboard,
            Ok(None) => {
                self.say(format!(
                    "{name} was forgotten or paired again elsewhere; restart the launcher to connect."
                ));
                return;
            }
            Err(error) => {
                self.say(rows::capitalized(&format!("{error:#}")));
                return;
            }
        };
        let watched = &mut self.hosts[index];
        watched.entry.known.share_clipboard = share_clipboard;
        let now = SystemTime::now();
        let id = watched.id;
        let name = watched.entry.name().to_owned();
        let host = watched.entry.known.clone();
        watched.entry.session_here = true;
        watched.entry.last_used = Some(now);
        self.session = Some(id);
        self.remembered.used(&host.address, now);
        self.window.set_notice("".into());
        self.save();
        let data_dir = self.data.dir().to_owned();
        let stats = self.remembered.show_stats;
        let started = std::thread::Builder::new()
            .name("macstream-session".into())
            .spawn(move || {
                let ended = session::run(&data_dir, &host.address, stats);
                post(move |app| app.ended(id, &name, ended));
            });
        if let Err(error) = started {
            self.ended(
                id,
                "",
                Err(error).context("could not start the session's thread"),
            );
        }
        self.retell();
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
                .set_pair_error("Enter the Mac's address.".into());
            return;
        }
        // The Mac shows the PIN in two groups of three.
        let pin: Pin = match pin.split_whitespace().collect::<String>().parse() {
            Ok(pin) => pin,
            Err(_) => {
                self.window
                    .set_pair_error("The PIN is the six digits the Mac shows.".into());
                return;
            }
        };
        self.window.set_pair_error("".into());
        self.window.set_pairing(true);
        let identity = Arc::clone(&self.identity);
        self.runtime.spawn(async move {
            let paired = macstream_net::pair(&identity, &address, &data::client_name(), &pin).await;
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
        // As saved, which keeps what an earlier pairing of the same Mac shared.
        let host = match self.data.known_hosts().and_then(|mut known| {
            known.add(host.clone())?;
            Ok(known.find(&host.address)?.clone())
        }) {
            Ok(host) => host,
            Err(error) => {
                self.window.set_pair_error(
                    rows::capitalized(&format!("could not save the pairing: {error:#}")).into(),
                );
                return;
            }
        };
        // Pairing again replaces the Mac's old card, as it replaced its entry on disk.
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
    }

    /// Sets whether sessions with a Mac share the clipboard, from its next session on.
    fn share_clipboard(&mut self, index: i32, on: bool) {
        let Some(index) = usize::try_from(index)
            .ok()
            .filter(|index| *index < self.hosts.len())
        else {
            return;
        };
        let known = &self.hosts[index].entry.known;
        let fingerprint = known.fingerprint;
        let sharing = macstream_proto::share::Sharing { clipboard: on };
        match self
            .data
            .known_hosts()
            .and_then(|mut hosts| Ok(hosts.set_sharing(fingerprint, sharing)?))
        {
            // Every card of the same Mac, as the setting follows the machine.
            Ok(true) => {
                for watched in &mut self.hosts {
                    if watched.entry.known.fingerprint == fingerprint {
                        watched.entry.known.share_clipboard = on;
                    }
                }
            }
            Ok(false) => {
                let name = self.hosts[index].entry.known.name.clone();
                self.say(format!(
                    "{name} was forgotten or paired again elsewhere; restart the launcher to change it."
                ));
            }
            Err(error) => {
                let name = self.hosts[index].entry.known.name.clone();
                self.say(rows::capitalized(&format!(
                    "could not change clipboard sharing with {name}: {error:#}"
                )));
            }
        }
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
        if let Err(error) = self
            .data
            .known_hosts()
            .and_then(|mut known| Ok(known.remove(&address)?))
        {
            self.say(rows::capitalized(&format!(
                "could not forget {name}: {error:#}"
            )));
            return;
        }
        self.hosts.remove(index);
        self.remembered.forget(&address);
        self.save();
        self.window.set_selected(-1);
        self.window.set_confirming_forget(false);
        self.retell();
    }
}

/// Changes only the rows that differ, so cards keep their hover and focus as readings move.
fn update<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (index, row) in rows.into_iter().enumerate() {
        if model.row_data(index).as_ref() != Some(&row) {
            model.set_row_data(index, row);
        }
    }
}
