//! Draws the launcher's window in each of its states to PNG files, without a display, from the
//! same rows the app builds. The Macs are made up.
//!
//! cargo run -p macstream-launcher --example snapshots -- <dir> [scale]

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use macstream_launcher::rows::{HostEntry, Observation};
use macstream_launcher::ui::{HostRow, Launcher, Page};
use macstream_net::NetError;
use macstream_net::identity::Fingerprint;
use macstream_net::store::KnownHost;
use macstream_proto::PROTOCOL_VERSION;
use macstream_proto::control::{Presence, Streaming};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, ModelRc, VecModel};

struct Offscreen {
    window: Rc<MinimalSoftwareWindow>,
}

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().context("usage: snapshots <dir> [scale]")?);
    let scale: f32 = args.next().map_or(Ok(1.0), |scale| scale.parse())?;
    std::fs::create_dir_all(&dir)?;

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen {
        window: Rc::clone(&window),
    }))
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    window.set_size(slint::LogicalSize::new(420.0, 600.0));
    let ui = Launcher::new()?;
    ui.show()?;
    ui.set_version("0.1.0".into());

    let now = SystemTime::now();
    let rows = |entries: &[HostEntry]| -> ModelRc<HostRow> {
        Rc::new(VecModel::from(
            entries
                .iter()
                .map(|entry| entry.row(now))
                .collect::<Vec<_>>(),
        ))
        .into()
    };

    let list = [
        streaming(now),
        answering(
            "Mac Studio",
            "192.168.1.31",
            &[1.1, 1.3, 1.2, 0.9, 1.6, 1.2, 1.1, 1.2],
            now,
        ),
        answering(
            "iMac, home",
            "10.8.0.12",
            &[14.1, 15.0, 14.6, 16.2, 14.6],
            now,
        ),
        away(now),
    ];
    ui.set_hosts(rows(&list));
    ui.set_online(3);
    ui.set_selected(1);
    save(&ui, &dir, "hosts")?;
    ui.set_selected(0);
    save(&ui, &dir, "streaming")?;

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
        answering("Mac Studio", "192.168.1.31", &[1.1, 1.3, 1.2], now),
    ];
    ui.set_hosts(rows(&trouble));
    ui.set_online(2);
    ui.set_selected(3);
    ui.set_confirming_forget(true);
    ui.set_notice("The session with Mac Studio ended: the Mac stopped sharing its screen.".into());
    save(&ui, &dir, "states")?;
    ui.set_confirming_forget(false);
    ui.set_selected(1);
    save(&ui, &dir, "not-paired")?;

    ui.set_notice("".into());
    ui.set_confirming_forget(false);
    ui.set_selected(-1);
    ui.set_hosts(rows(&[]));
    ui.set_online(0);
    save(&ui, &dir, "empty")?;

    ui.set_page(Page::Pair);
    ui.set_pair_address("192.168.1.20".into());
    ui.set_pair_pin("483 21".into());
    ui.set_pair_error("The PIN is wrong. Check the six digits the Mac shows and try again.".into());
    save(&ui, &dir, "pair")?;

    ui.set_page(Page::Settings);
    ui.set_show_stats(true);
    save(&ui, &dir, "settings")?;
    Ok(())
}

fn known(name: &str, address: &str) -> KnownHost {
    KnownHost {
        name: name.into(),
        address: address.into(),
        fingerprint: Fingerprint([1; 32]),
    }
}

fn presence(name: &str, streaming: Streaming) -> Observation {
    Observation::Presence(Presence {
        protocol: PROTOCOL_VERSION,
        host_name: name.into(),
        streaming,
    })
}

fn answering(name: &str, address: &str, round_trips: &[f64], now: SystemTime) -> HostEntry {
    let mut entry = HostEntry::new(
        known(name, address),
        Some(now - Duration::from_secs(86_400 + 3_600)),
    );
    entry.observe(presence(name, Streaming::Nobody), now);
    for ms in round_trips {
        entry.observe(
            Observation::RoundTrip(Duration::from_secs_f64(ms / 1e3)),
            now,
        );
    }
    entry
}

fn streaming(now: SystemTime) -> HostEntry {
    let mut entry = HostEntry::new(known("MacBook Pro", "192.168.1.20"), Some(now));
    entry.session_here = true;
    entry.observe(presence("MacBook Pro", Streaming::You), now);
    entry
}

fn in_use(now: SystemTime) -> HostEntry {
    let mut entry = HostEntry::new(known("MacBook Pro", "192.168.1.20"), None);
    entry.observe(
        presence("MacBook Pro", Streaming::Other("LAPTOP".into())),
        now,
    );
    entry
}

fn away(now: SystemTime) -> HostEntry {
    let mut entry = HostEntry::new(known("Mac mini, office", "192.168.1.44"), None);
    entry.observe(
        presence("Mac mini, office", Streaming::Nobody),
        now - Duration::from_secs(400),
    );
    entry.observe(
        Observation::Failed(NetError::Connection(quinn_timed_out())),
        now - Duration::from_secs(390),
    );
    entry
}

fn refused(name: &str, address: &str, error: NetError) -> HostEntry {
    let mut entry = HostEntry::new(known(name, address), None);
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
