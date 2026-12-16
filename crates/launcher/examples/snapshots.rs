//! Draws the launcher's window in each of its states to PNG files, without a display, from the
//! same rows the app builds. The Macs are made up. The clock is the example's own, so it also
//! draws frames in the middle of a transition.
//!
//! cargo run -p macstream-launcher --example snapshots -- <dir> [scale]

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use macstream_launcher::rows::{HostEntry, Observation};
use macstream_launcher::state::{Format, Notes};
use macstream_launcher::ui::{HostRow, Launcher, Page};
use macstream_net::NetError;
use macstream_net::identity::Fingerprint;
use macstream_net::store::KnownHost;
use macstream_proto::PROTOCOL_VERSION;
use macstream_proto::control::{Machine, Os, Presence, Streaming, VideoFormat};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

/// Long enough for every transition to finish.
const SETTLE: Duration = Duration::from_secs(1);

struct Offscreen {
    window: Rc<MinimalSoftwareWindow>,
    clock: Rc<Cell<Duration>>,
}

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.clock.get()
    }
}

struct Camera {
    ui: Launcher,
    clock: Rc<Cell<Duration>>,
    dir: PathBuf,
}

impl Camera {
    /// Moves the clock on and lets animations catch up.
    fn advance(&self, by: Duration) {
        self.clock.set(self.clock.get() + by);
        slint::platform::update_timers_and_animations();
    }

    /// Saves the window once whatever just changed has finished moving.
    fn settled(&self, name: &str) -> Result<()> {
        self.advance(SETTLE);
        self.save(name)
    }

    fn save(&self, name: &str) -> Result<()> {
        save(&self.ui, &self.dir, name)
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().context("usage: snapshots <dir> [scale]")?);
    let scale: f32 = args.next().map_or(Ok(1.0), |scale| scale.parse())?;
    std::fs::create_dir_all(&dir)?;

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(Offscreen {
        window: Rc::clone(&window),
        clock: Rc::clone(&clock),
    }))
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    window.set_size(slint::LogicalSize::new(420.0, 600.0));
    let ui = Launcher::new()?;
    ui.show()?;
    ui.set_version("0.1.0".into());
    let camera = Camera { ui, clock, dir };
    let ui = &camera.ui;

    let now = SystemTime::now();
    let rows = |entries: &[HostEntry]| -> Rc<VecModel<HostRow>> {
        Rc::new(VecModel::from(
            entries
                .iter()
                .map(|entry| entry.row(now))
                .collect::<Vec<_>>(),
        ))
    };

    // Every kind of Mac, and a reading in each tone.
    let mut studio = answering(
        "Mac Studio",
        "192.168.1.31",
        Machine::Compact,
        &[1.1, 1.3, 1.2, 0.9, 1.6, 1.2, 1.1, 1.2],
        now,
    );
    studio.last_stream = Some(Format {
        video: VideoFormat::HevcMain444_10,
        width: 2560,
        height: 1440,
        fps: 60,
    });
    let list = [
        streaming(now),
        studio,
        answering(
            "iMac, home",
            "10.8.0.12",
            Machine::AllInOne,
            &[14.1, 15.0, 16.6, 18.2, 21.4],
            now,
        ),
        answering(
            "Mac Pro, studio",
            "10.8.0.40",
            Machine::Tower,
            &[62.0, 75.5, 81.2, 79.9, 80.4, 84.1],
            now,
        ),
        away(now),
    ];
    let hosts = rows(&list);
    ui.set_hosts(ModelRc::from(Rc::clone(&hosts)));
    ui.set_online(4);
    ui.set_selected(1);
    camera.settled("hosts")?;

    // Halfway through opening the next card, while the last one stays open through the time a
    // double-click takes, then halfway through closing it.
    ui.set_selected(3);
    camera.advance(Duration::from_millis(70));
    camera.save("opening")?;
    camera.advance(Duration::from_millis(490));
    camera.save("closing")?;
    camera.settled("slow")?;

    // A reading rolling from healthy towards slow.
    let mut row = hosts.row_data(1).context("the Mac Studio row")?;
    row.reading = 38.0;
    row.tone = macstream_launcher::ui::Tone::Warn;
    hosts.set_row_data(1, row);
    camera.advance(Duration::from_millis(120));
    camera.save("rolling")?;
    camera.advance(SETTLE);
    ui.set_selected(0);
    camera.settled("streaming")?;

    let trouble = [
        in_use(now),
        refused(
            "Office iMac",
            "192.168.1.52",
            NetError::Closed(macstream_proto::CloseCode::NotPaired),
        ),
        refused(
            "Old MacBook",
            "192.168.1.60",
            NetError::VersionMismatch { host: None },
        ),
        answering(
            "Mac Studio",
            "192.168.1.31",
            Machine::Compact,
            &[1.1, 1.3, 1.2],
            now,
        ),
    ];
    ui.set_hosts(ModelRc::from(rows(&trouble)));
    ui.set_online(2);
    ui.set_selected(3);
    ui.set_confirming_forget(true);
    ui.set_notice("The session with Mac Studio ended: the Mac stopped sharing its screen.".into());
    camera.settled("states")?;
    ui.set_confirming_forget(false);
    ui.set_selected(1);
    camera.settled("not-paired")?;
    ui.set_selected(0);
    camera.settled("in-use")?;

    let mut connecting = answering(
        "MacBook Pro",
        "192.168.1.20",
        Machine::Laptop,
        &[0.9, 1.0],
        now,
    );
    connecting.session_here = true;
    let mut pending = [
        HostEntry::new(known("Mac mini", "192.168.1.44"), None, Notes::default()),
        connecting,
        answering("Mac Studio", "192.168.1.31", Machine::Compact, &[], now),
        refused(
            "iMac",
            "192.168.1.52",
            NetError::Protocol("the host sent a malformed reply"),
        ),
    ];
    ui.set_notice("".into());
    ui.set_hosts(ModelRc::from(rows(&pending)));
    ui.set_online(2);
    ui.set_selected(-1);
    camera.settled("pending")?;
    // A Mac still being checked takes a connection before it first answers.
    pending[1].session_here = false;
    ui.set_hosts(ModelRc::from(rows(&pending)));
    ui.set_selected(0);
    camera.settled("checking")?;

    ui.set_hosts(ModelRc::from(rows(&[])));
    ui.set_online(0);
    camera.settled("empty")?;

    ui.set_page(Page::Pair);
    ui.set_pair_address("192.168.1.20".into());
    ui.set_pair_pin("483 21".into());
    ui.set_pair_error("The PIN is wrong. Check the six digits the Mac shows and try again.".into());
    camera.settled("pair")?;
    ui.set_pair_error("".into());
    ui.set_pair_pin("483 210".into());
    ui.set_pairing(true);
    camera.settled("pairing")?;

    ui.set_page(Page::Settings);
    ui.set_show_stats(true);
    camera.settled("settings")?;
    Ok(())
}

fn known(name: &str, address: &str) -> KnownHost {
    KnownHost {
        name: name.into(),
        address: address.into(),
        fingerprint: Fingerprint([1; 32]),
        share_clipboard: true,
    }
}

fn presence(name: &str, streaming: Streaming, machine: Machine) -> Observation {
    Observation::Presence(Presence {
        protocol: PROTOCOL_VERSION,
        host_name: name.into(),
        streaming,
        os: Os::MacOs,
        machine: Some(machine),
        displays: Vec::new(),
    })
}

fn answering(
    name: &str,
    address: &str,
    machine: Machine,
    round_trips: &[f64],
    now: SystemTime,
) -> HostEntry {
    let mut entry = HostEntry::new(
        known(name, address),
        Some(now - Duration::from_secs(86_400 + 3_600)),
        Notes::default(),
    );
    entry.observe(presence(name, Streaming::Nobody, machine), now);
    for ms in round_trips {
        entry.observe(
            Observation::RoundTrip(Duration::from_secs_f64(ms / 1e3)),
            now,
        );
    }
    entry
}

fn streaming(now: SystemTime) -> HostEntry {
    let mut entry = HostEntry::new(
        known("MacBook Pro", "192.168.1.20"),
        Some(now),
        Notes::default(),
    );
    entry.session_here = true;
    entry.observe(
        presence("MacBook Pro", Streaming::You, Machine::Laptop),
        now,
    );
    entry
}

fn in_use(now: SystemTime) -> HostEntry {
    let mut entry = HostEntry::new(known("MacBook Pro", "192.168.1.20"), None, Notes::default());
    entry.observe(
        presence(
            "MacBook Pro",
            Streaming::Other("LAPTOP".into()),
            Machine::Laptop,
        ),
        now,
    );
    entry
}

fn away(now: SystemTime) -> HostEntry {
    let mut entry = HostEntry::new(
        known("Mac mini, office", "192.168.1.44"),
        None,
        Notes::default(),
    );
    entry.observe(
        presence("Mac mini, office", Streaming::Nobody, Machine::Compact),
        now - Duration::from_secs(400),
    );
    entry.observe(
        Observation::Failed(NetError::Connection(quinn_timed_out())),
        now - Duration::from_secs(390),
    );
    entry
}

fn refused(name: &str, address: &str, error: NetError) -> HostEntry {
    let mut entry = HostEntry::new(known(name, address), None, Notes::default());
    entry.observe(Observation::Failed(error), SystemTime::now());
    entry
}

fn quinn_timed_out() -> quinn::ConnectionError {
    quinn::ConnectionError::TimedOut
}

fn save(ui: &Launcher, dir: &Path, name: &str) -> Result<()> {
    let snapshot = ui.window().take_snapshot()?;
    let path = dir.join(format!("{name}.png"));
    let file = std::fs::File::create(&path)?;
    let mut encoder = png::Encoder::new(file, snapshot.width(), snapshot.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()?
        .write_image_data(snapshot.as_bytes())?;
    println!("{}", path.display());
    Ok(())
}
