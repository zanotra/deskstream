//! Draws the launcher's window in each of its states to PNG files, without a display, from the
//! same rows the app builds. The devices are made up.
//!
//! cargo run -p deskstream-launcher --example snapshots -- <dir> [scale] [width]

use std::path::{Path, PathBuf};

use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use deskstream_client::settings::Settings;
use deskstream_launcher::core::{Update, update_view};
use deskstream_launcher::host_ui::{self, HostViewState};
use deskstream_launcher::pages::{self, Change, Section, System, Target};
use deskstream_launcher::rows::{HostEntry, Observation};
use deskstream_launcher::state::{Format, Notes};
use deskstream_launcher::ui::{HostRow, InputEvent, LauncherView, Page, SetupStep, ViewState};
use deskstream_launcher::{DEFAULT_HEIGHT, DEFAULT_WIDTH};
use deskstream_net::NetError;
use deskstream_net::identity::Fingerprint;
use deskstream_net::store::{KnownHost, PairedClient};
use deskstream_proto::PROTOCOL_VERSION;
use deskstream_proto::control::{Machine, Os, Presence, Streaming, VideoFormat};
use deskstream_update::Version;
/// Where General's Check now button is, found by looking at its snapshot.
const CHECK_NOW_Y: f32 = 491.;
struct Camera {
    dir: PathBuf,
    width: f32,
    scale: f32,
}
impl Camera {
    fn save(&self, ui: &ViewState, name: &str) -> Result<()> {
        self.capture(ui, name, self.width, &[])
    }
    /// Draws the window after each event in turn.
    fn capture(&self, ui: &ViewState, name: &str, width: f32, events: &[InputEvent]) -> Result<()> {
        // Taken before the view starts its clock, so a spinner is always drawn at its first angle.
        let now = Instant::now();
        let mut view = LauncherView::new(ui.clone());
        let w = (width * self.scale).round() as u32;
        let h = (DEFAULT_HEIGHT * self.scale).round() as u32;
        for event in events {
            view.render(w, h, self.scale, now);
            view.input(event.clone());
        }
        let snapshot = view
            .render(w, h, self.scale, now)
            .context("could not render snapshot")?;
        save(snapshot, &self.dir, name)
    }
}
fn main() -> Result<()> {
    deskstream_client::text::check_system_fonts()?;
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(
        args.next()
            .context("usage: snapshots <dir> [scale] [width]")?,
    );
    let scale: f32 = args.next().map_or(Ok(1.0), |scale| scale.parse())?;
    let width: f32 = args
        .next()
        .map_or(Ok(DEFAULT_WIDTH), |width| width.parse())?;
    std::fs::create_dir_all(&dir)?;

    let camera = Camera { dir, width, scale };
    let ui = &mut ViewState {
        version: env!("CARGO_PKG_VERSION").into(),
        ..Default::default()
    };
    let now = SystemTime::now();
    let rows =
        |entries: &[HostEntry]| -> Vec<HostRow> { entries.iter().map(|e| e.row(now)).collect() };
    // Every kind of machine, and a reading in each tone.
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
    ui.hosts = rows(&list);
    ui.selected = 1;
    camera.save(ui, "hosts")?;

    ui.selected = 3;
    camera.save(ui, "slow")?;
    let row = &mut ui.hosts[1];
    row.reading = 38.;
    row.tone = deskstream_launcher::ui::Tone::Warn;
    camera.save(ui, "higher-latency")?;
    ui.selected = 0;
    camera.save(ui, "streaming")?;
    ui.light_theme = true;
    camera.save(ui, "light-streaming")?;
    ui.light_theme = false;

    let trouble = [
        in_use(now),
        refused(
            "Office iMac",
            "192.168.1.52",
            NetError::Closed(deskstream_proto::CloseCode::NotPaired),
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
    ui.hosts = rows(&trouble);
    ui.selected = 3;
    ui.confirming_forget = true;
    ui.notice =
        "The session with Mac Studio ended: there was no keyboard or mouse input for the idle \
         time set in Settings."
            .into();
    camera.save(ui, "states")?;
    ui.confirming_forget = false;
    ui.selected = 1;
    camera.save(ui, "not-paired")?;
    ui.selected = 0;
    camera.save(ui, "in-use")?;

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
    ui.notice = "".into();
    ui.hosts = rows(&pending);
    ui.selected = -1;
    camera.save(ui, "pending")?;
    // A device still being checked takes a connection before it first answers.
    pending[1].session_here = false;
    ui.hosts = rows(&pending);
    ui.selected = 0;
    camera.save(ui, "checking")?;
    // Silent for a moment, but the check goes on, so it still takes one.
    pending[0].observe(Observation::Unanswered, now);
    ui.hosts = rows(&pending);
    camera.save(ui, "unanswered")?;
    pending[0].observe(
        Observation::Failed(NetError::Connection(quinn_timed_out())),
        now,
    );
    ui.hosts = rows(&pending);
    camera.save(ui, "not-answering")?;

    ui.hosts = rows(&[]);
    camera.save(ui, "empty")?;

    ui.page = Page::Pair;
    ui.pair_address = "192.168.1.20".into();
    ui.pair_pin = "483 21".into();
    ui.pair_error = "The PIN is wrong. Check the six digits the device shows and try again.".into();
    camera.save(ui, "pair")?;
    ui.pair_error = "".into();
    ui.pair_pin = "483 210".into();
    ui.pairing = true;
    camera.save(ui, "pairing")?;

    settings_pages(ui, &camera, &list, now)?;
    title_bar(ui, &camera, rows(&list))?;
    updates(ui, &camera, rows(&list))?;
    Ok(())
}

/// The title bar as Windows would show it: inactive, and with the pointer over close, in both
/// themes. Then as a Mac would, with room at left for the buttons the system draws.
fn title_bar(ui: &mut ViewState, camera: &Camera, hosts: Vec<HostRow>) -> Result<()> {
    ui.page = Page::Hosts;
    ui.hosts = hosts;
    ui.selected = -1;
    for (theme, light) in [("dark", false), ("light", true)] {
        ui.light_theme = light;
        camera.save(ui, &format!("{theme}-bar"))?;
        ui.window_active = false;
        camera.save(ui, &format!("{theme}-bar-inactive"))?;
        ui.window_active = true;
        camera.capture(
            ui,
            &format!("{theme}-bar-close-hover"),
            camera.width,
            &[InputEvent::PointerMoved {
                x: camera.width - 23.,
                y: 20.,
            }],
        )?;
        let is_macos = std::mem::replace(&mut ui.is_macos, true);
        camera.save(ui, &format!("{theme}-bar-mac"))?;
        ui.is_macos = is_macos;
    }
    ui.light_theme = false;
    camera.capture(ui, "dark-wide", 1000., &[])
}
/// A click at a point, in the window's logical pixels.
fn click(x: f32, y: f32) -> [InputEvent; 2] {
    [
        InputEvent::PointerDown { x, y },
        InputEvent::PointerUp { x, y },
    ]
}
/// The update icon beside the version, and its popup in each state, opened from the icon and
/// from Check now in General, in both themes.
fn updates(ui: &mut ViewState, camera: &Camera, hosts: Vec<HostRow>) -> Result<()> {
    let next = Version::new(0, 4, 0);
    let states = [
        ("checking", Update::Checking, false),
        ("latest", Update::Latest, false),
        ("available", Update::Available(next.clone()), false),
        (
            "available-in-session",
            Update::Available(next.clone()),
            true,
        ),
        (
            "downloading",
            Update::Downloading {
                version: next.clone(),
                done: 12_400_000,
                total: Some(31_000_000),
            },
            false,
        ),
        ("ready-in-session", Update::Ready(next.clone()), true),
        ("installing", Update::Installing(next.clone()), false),
        ("installed", Update::Installed(next.clone()), false),
        (
            "failed",
            Update::Failed {
                version: Some(next.clone()),
                error: "Updating C:\\Program Files\\deskstream\\deskstream.exe needs an \
                        administrator, and Windows' prompt was not approved. Try again and choose \
                        Yes."
                    .into(),
            },
            false,
        ),
        (
            "check-failed",
            Update::Failed {
                version: None,
                error: "Could not fetch https://github.com/zanotra/deskstream/releases/latest/\
                        download/SHA256SUMS.txt: timeout."
                    .into(),
            },
            false,
        ),
    ];
    // The icon left of the version in the footer, 56 pixels tall.
    let icon = click(
        (camera.width - (camera.width.min(640.) - 32.)) / 2. + 8.,
        DEFAULT_HEIGHT - 56. + 28.,
    );
    for (theme, light) in [("dark", false), ("light", true)] {
        ui.light_theme = light;
        ui.page = Page::Hosts;
        ui.hosts = hosts.clone();
        ui.selected = -1;
        ui.update = update_view(&Update::Available(next.clone()), false);
        camera.save(ui, &format!("{theme}-update-badge"))?;
        for (slug, update, in_session) in &states {
            ui.update = update_view(update, *in_session);
            // A check's answer has no icon: Check now opens it.
            if ui.update.badge {
                ui.page = Page::Hosts;
                camera.capture(ui, &format!("{theme}-update-{slug}"), camera.width, &icon)?;
            }
        }
        ui.page = Page::Section;
        ui.section_title = Section::General.title().into();
        ui.section_purpose = Section::General.purpose().into();
        ui.section_rows = pages::rows(Section::General, &Settings::default(), &System::default());
        for (slug, update, in_session) in &states {
            ui.update = update_view(update, *in_session);
            if !ui.update.badge || *slug == "available" {
                camera.capture(
                    ui,
                    &format!("{theme}-general-update-{slug}"),
                    camera.width,
                    &click(camera.width - 60., CHECK_NOW_Y),
                )?;
            }
        }
    }
    ui.light_theme = false;
    ui.update = Default::default();
    Ok(())
}
/// The settings index, each section, a select open, a device's own page and its card, in both
/// themes, from the same rows the app builds.
fn settings_pages(
    ui: &mut ViewState,
    camera: &Camera,
    list: &[HostEntry],
    now: SystemTime,
) -> Result<()> {
    let system = System {
        start_at_sign_in: true,
        speakers: vec![
            ("{speakers}".into(), "Speakers (Realtek Audio)".into()),
            ("{headphones}".into(), "Headphones (USB Audio)".into()),
        ],
        microphones: vec![("{usb}".into(), "Microphone (USB Audio)".into())],
        host_summary: "Listening on 192.0.2.21".into(),
        mac_keep_displays: true,
    };
    let studio = list[1].known.fingerprint;
    let mut settings = Settings::default();
    pages::rename(&mut settings, studio, "Studio");
    for (id, change) in [
        ("device-format", Change::Chosen(4)),
        ("device-bitrate", Change::Entered("40".into())),
        ("device-sound", Change::Chosen(2)),
    ] {
        pages::apply(&mut settings, &system, Target::Device(studio), id, change)
            .map_err(|error| anyhow::anyhow!(error))?;
    }
    ui.sections = pages::links(&settings, &system);
    for light in [false, true] {
        let theme = if light { "light" } else { "dark" };
        ui.light_theme = light;

        ui.page = Page::Settings;
        camera.save(ui, &format!("{theme}-settings"))?;
        if !light {
            ui.page_notice =
                "Could not open C:\\Users\\Sam\\AppData\\Roaming\\deskstream\\settings.json: \
                 there is no app to open it with"
                    .into();
            camera.save(ui, "dark-settings-notice")?;
            ui.page_notice = "".into();
        }
        for section in Section::ALL {
            if section == Section::Host {
                continue;
            }
            ui.page = Page::Section;
            ui.section_title = section.title().into();
            ui.section_purpose = section.purpose().into();
            ui.section_rows = pages::rows(section, &settings, &system);
            ui.open_select = "".into();
            let slug = section.title().to_lowercase().replace(' ', "-");
            camera.save(ui, &format!("{theme}-{slug}"))?;
        }
        // Without starting at sign-in, showing the window then is kept but disabled.
        let mut manual = settings.clone();
        manual.general.show_window_at_sign_in = true;
        ui.section_title = Section::General.title().into();
        ui.section_purpose = Section::General.purpose().into();
        ui.section_rows = pages::rows(Section::General, &manual, &System::default());
        camera.save(ui, &format!("{theme}-general-manual-start"))?;
        host_pages(ui, camera, &settings, &system, theme)?;
        ui.section_title = Section::Video.title().into();
        ui.section_purpose = Section::Video.purpose().into();
        ui.page = Page::Section;
        let mut fast = settings.clone();
        fast.video.frame_rate = deskstream_client::settings::FrameRate::Limit(120);
        fast.video.format = deskstream_client::settings::Format::Only(VideoFormat::H264);
        ui.section_rows = pages::rows(Section::Video, &fast, &system);
        camera.save(ui, &format!("{theme}-video-120"))?;
        ui.section_rows = pages::rows(Section::Video, &settings, &system);
        ui.open_select = "format".into();
        camera.save(ui, &format!("{theme}-video-format-open"))?;
        ui.open_select = "".into();
        ui.page_notice = "Enter a bitrate from 2 to 500 Mb/s, or leave it empty.".into();
        camera.save(ui, &format!("{theme}-video-notice"))?;
        ui.page_notice = "".into();

        // Windows at connect with no made displays: a set number of them.
        let mut windows = settings.clone();
        pages::apply(
            &mut windows,
            &system,
            Target::Every,
            "windows",
            Change::Chosen(2),
        )
        .map_err(|error| anyhow::anyhow!(error))?;
        ui.section_title = Section::Displays.title().into();
        ui.section_purpose = Section::Displays.purpose().into();
        ui.section_rows = pages::rows(Section::Displays, &windows, &system);
        camera.save(ui, &format!("{theme}-displays-window-count"))?;

        // A device with a nickname and its own format, bitrate and sound.
        let rows: Vec<HostRow> = list
            .iter()
            .map(|entry| {
                let fingerprint = entry.known.fingerprint;
                let mut row = entry.row(now);
                row.name = settings.display_name(fingerprint, &row.name).into();
                row.overrides = pages::overrides(&settings, fingerprint);
                row
            })
            .collect();
        ui.hosts = rows;
        ui.notice = "".into();
        ui.page = Page::Hosts;
        ui.selected = 1;
        camera.save(ui, &format!("{theme}-card"))?;
        // The widest second line a card can have: the longest stream line beside the longest
        // action, at the widths the window can take.
        let mut widest: Vec<HostRow> = list.iter().map(|entry| entry.row(now)).collect();
        widest[1].format = "HEVC 4:4:4 10-bit · 5120×2880 · 120 Hz".into();
        widest[1].action = "Pair again".into();
        widest[1].action_glyph = deskstream_launcher::ui::Glyph::Link;
        widest[1].overrides = pages::overrides(&settings, studio);
        ui.hosts = widest;
        for width in [360.0, 420.0, 480.0, DEFAULT_WIDTH] {
            camera.capture(ui, &format!("{theme}-card-{width}"), width, &[])?;
        }

        ui.page = Page::Device;
        ui.device_title = "Studio".into();
        ui.device_name = "Mac Studio".into();
        ui.device_nickname = "Studio".into();
        ui.device_purpose = "Mac Studio · 192.168.1.31".into();
        ui.device_rows = pages::device_rows(&settings, studio);
        camera.save(ui, &format!("{theme}-device"))?;
        // A choice too wide for its segments, shown as a select and opened.
        ui.open_select = "device-made".into();
        camera.save(ui, &format!("{theme}-device-made-open"))?;
        ui.open_select = "".into();
    }
    ui.light_theme = false;
    Ok(())
}

fn host_pages(
    ui: &mut ViewState,
    camera: &Camera,
    settings: &Settings,
    system: &System,
    theme: &str,
) -> Result<()> {
    ui.host_default_name = "Mac Pro".into();
    ui.host_name = "".into();
    ui.host_return_page = Page::Settings;

    let fp1 = Fingerprint([0x1a; 32]);
    let fp2 = Fingerprint([0x2b; 32]);
    let clients = vec![
        PairedClient {
            name: "Office PC".into(),
            fingerprint: fp1,
            paired_at: 0,
            share_clipboard: true,
        },
        PairedClient {
            name: "MacBook Pro".into(),
            fingerprint: fp2,
            paired_at: 0,
            share_clipboard: false,
        },
    ];

    let apply_state = |ui: &mut ViewState,
                       state: &HostViewState,
                       shown: &[PairedClient],
                       active: Option<Fingerprint>| {
        state.populate(ui, shown, active);
        ui.host_rows = pages::host_rows(settings, system.mac_keep_displays);
    };

    // Host off.
    ui.is_macos = true;
    ui.perm_screen_recording = true;
    ui.perm_accessibility = true;
    apply_state(ui, &HostViewState::default(), &clients, None);
    ui.page = Page::Host;
    camera.save(ui, &format!("{theme}-host-off"))?;

    // Host listening on macOS with one paired device (no PIN, and with PIN open).
    let idle = HostViewState {
        enabled: true,
        running: true,
        address: "192.0.2.21".into(),
        ..HostViewState::default()
    };
    apply_state(ui, &idle, &clients[..1], None);
    camera.save(ui, &format!("{theme}-host-mac"))?;

    let listening = HostViewState {
        enabled: true,
        running: true,
        address: "192.0.2.21".into(),
        pairing_pin: Some("482 915".into()),
        pairing_remaining_secs: Some(107),
        ..HostViewState::default()
    };
    apply_state(ui, &listening, &clients[..1], None);
    camera.save(ui, &format!("{theme}-host-mac-pin"))?;

    // Host listening with two paired clients and open pairing PIN.
    apply_state(ui, &listening, &clients, None);
    camera.save(ui, &format!("{theme}-host-pairing"))?;

    ui.confirming_unpair = 0;
    camera.save(ui, &format!("{theme}-host-unpair"))?;
    ui.confirming_unpair = -1;

    // Host streaming to a connected client.
    let streaming = HostViewState {
        enabled: true,
        running: true,
        address: "192.0.2.21".into(),
        session_client: Some("Office PC".into()),
        ..HostViewState::default()
    };
    apply_state(ui, &streaming, &clients, Some(fp1));
    camera.save(ui, &format!("{theme}-host-streaming"))?;

    // A Windows host that found no video encoder, as on a PC without an NVIDIA GPU.
    ui.is_macos = false;
    let no_encoder = HostViewState {
        error: Some(host_ui::no_encoder(true)),
        ..idle.clone()
    };
    apply_state(ui, &no_encoder, &clients[..1], None);
    camera.save(ui, &format!("{theme}-host-no-encoder"))?;
    ui.is_macos = true;

    // Home page with the quiet Hosting pill in the header.
    apply_state(ui, &idle, &clients, None);
    ui.page = Page::Hosts;
    camera.save(ui, &format!("{theme}-home-hosting"))?;

    // Guided Mac start flow: role choice, partial permissions, all permissions granted, ready.
    ui.is_macos = true;
    ui.setup_device_noun = "Mac".into();
    ui.setup_first_run = true;
    ui.page = Page::Setup;
    ui.setup_step = SetupStep::Role;
    camera.save(ui, &format!("{theme}-setup-role"))?;
    ui.page_notice = "Could not read launcher.json. Invalid JSON at line 1.".into();
    camera.save(ui, &format!("{theme}-setup-notice"))?;
    ui.page_notice = "".into();

    ui.setup_step = SetupStep::Permissions;
    ui.perm_screen_recording = true;
    ui.perm_accessibility = false;
    ui.perm_blackhole = false;
    camera.save(ui, &format!("{theme}-setup-perms-partial"))?;

    ui.perm_accessibility = true;
    camera.save(ui, &format!("{theme}-setup-perms-ready"))?;

    apply_state(ui, &listening, &clients, None);
    ui.page = Page::Setup;
    ui.setup_step = SetupStep::Ready;
    camera.save(ui, &format!("{theme}-setup-ready"))?;

    // Reset badge so subsequent snapshots match the original client-only header.
    ui.is_macos = false;
    apply_state(ui, &HostViewState::default(), &clients, None);
    Ok(())
}

fn known(name: &str, address: &str) -> KnownHost {
    // One certificate per address, as each device has its own.
    let mut fingerprint = [0; 32];
    for (byte, from) in fingerprint.iter_mut().zip(address.bytes()) {
        *byte = from;
    }
    KnownHost {
        name: name.into(),
        address: address.into(),
        fingerprint: Fingerprint(fingerprint),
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
        makes_displays: false,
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

fn save(snapshot: &tiny_skia::Pixmap, dir: &Path, name: &str) -> Result<()> {
    let path = dir.join(format!("{name}.png"));
    let file = std::fs::File::create(&path)?;
    let mut encoder = png::Encoder::new(file, snapshot.width(), snapshot.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(snapshot.data())?;
    println!("{}", path.display());
    Ok(())
}
