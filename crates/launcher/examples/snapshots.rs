//! Draws the launcher's window in each of its states to PNG files, without a display, from the
//! same rows the app builds. The devices are made up. The clock is the example's own, so it also
//! draws frames in the middle of a transition.
//!
//! cargo run -p deskstream-launcher --example snapshots -- <dir> [scale] [width]

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use deskstream_client::settings::Settings;
use deskstream_launcher::host_ui::{self, HostViewState};
use deskstream_launcher::pages::{self, Change, Section, System, Target};
use deskstream_launcher::rows::{HostEntry, Observation};
use deskstream_launcher::state::{Format, Notes};
use deskstream_launcher::ui::{
    Chrome, HostRow, Launcher, Page, PairedClientRow, SettingRow, SetupStep, Theme,
};
use deskstream_launcher::{DEFAULT_HEIGHT, DEFAULT_WIDTH, update};
use deskstream_net::NetError;
use deskstream_net::identity::Fingerprint;
use deskstream_net::store::{KnownHost, PairedClient};
use deskstream_proto::PROTOCOL_VERSION;
use deskstream_proto::control::{Machine, Os, Presence, Streaming, VideoFormat};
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
    /// The window's width for every state but the card's own widths.
    width: f32,
}

impl Camera {
    /// Moves the clock on and lets animations catch up.
    fn advance(&self, by: Duration) {
        self.clock.set(self.clock.get() + by);
        slint::platform::update_timers_and_animations();
    }

    /// Saves the window once whatever just changed has finished moving. A frame is drawn first,
    /// as a window would: elements shown for the first time are made then, and their entrance
    /// runs from there.
    fn settled(&self, name: &str) -> Result<()> {
        self.ui.window().take_snapshot()?;
        self.advance(SETTLE);
        self.save(name)
    }

    fn save(&self, name: &str) -> Result<()> {
        save(&self.ui, &self.dir, name)
    }
}

fn main() -> Result<()> {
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
    window.set_size(slint::LogicalSize::new(width, DEFAULT_HEIGHT));
    let ui = Launcher::new()?;
    ui.show()?;
    ui.set_version("0.1.0".into());
    let camera = Camera {
        ui,
        clock,
        dir,
        width,
    };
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
    let hosts = rows(&list);
    ui.set_hosts(ModelRc::from(Rc::clone(&hosts)));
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
    row.tone = deskstream_launcher::ui::Tone::Warn;
    hosts.set_row_data(1, row);
    camera.advance(Duration::from_millis(120));
    camera.save("rolling")?;
    camera.advance(SETTLE);
    ui.set_selected(0);
    camera.settled("streaming")?;
    ui.global::<Theme>().set_light(true);
    camera.settled("light-streaming")?;
    ui.global::<Theme>().set_light(false);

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
    ui.set_hosts(ModelRc::from(rows(&trouble)));
    ui.set_selected(3);
    ui.set_confirming_forget(true);
    ui.set_notice(
        "The session with Mac Studio ended: there was no keyboard or mouse input for the idle \
         time set in Settings."
            .into(),
    );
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
    ui.set_selected(-1);
    camera.settled("pending")?;
    // A device still being checked takes a connection before it first answers.
    pending[1].session_here = false;
    ui.set_hosts(ModelRc::from(rows(&pending)));
    ui.set_selected(0);
    camera.settled("checking")?;

    ui.set_hosts(ModelRc::from(rows(&[])));
    camera.settled("empty")?;

    ui.set_page(Page::Pair);
    ui.set_pair_address("192.168.1.20".into());
    ui.set_pair_pin("483 21".into());
    ui.set_pair_error(
        "The PIN is wrong. Check the six digits the device shows and try again.".into(),
    );
    camera.settled("pair")?;
    ui.set_pair_error("".into());
    ui.set_pair_pin("483 210".into());
    ui.set_pairing(true);
    camera.settled("pairing")?;

    settings_pages(&camera, &list, now)?;
    title_bar(&camera, rows(&list))?;
    Ok(())
}

/// The title bar as Windows would show it: inactive, and with the pointer over close, in both
/// themes.
fn title_bar(camera: &Camera, hosts: Rc<VecModel<HostRow>>) -> Result<()> {
    let ui = &camera.ui;
    let chrome = ui.global::<Chrome>();
    ui.set_page(Page::Hosts);
    ui.set_hosts(ModelRc::from(hosts));
    ui.set_selected(-1);
    for (theme, light) in [("dark", false), ("light", true)] {
        ui.global::<Theme>().set_light(light);
        camera.settled(&format!("{theme}-bar"))?;
        chrome.set_active(false);
        camera.settled(&format!("{theme}-bar-inactive"))?;
        chrome.set_active(true);
        let close = slint::LogicalPosition::new(DEFAULT_WIDTH - 23.0, 20.0);
        ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position: close });
        camera.settled(&format!("{theme}-bar-close-hover"))?;
        ui.window().dispatch_event(WindowEvent::PointerExited);
        camera.advance(SETTLE);
    }
    ui.global::<Theme>().set_light(false);
    // Widened, the pages keep to a centred column.
    ui.window()
        .set_size(slint::LogicalSize::new(1000.0, DEFAULT_HEIGHT));
    camera.settled("dark-wide")?;
    ui.window()
        .set_size(slint::LogicalSize::new(DEFAULT_WIDTH, DEFAULT_HEIGHT));
    Ok(())
}

/// The settings index, each section, a select open, a device's own page and its card, in both
/// themes, from the same rows the app builds.
fn settings_pages(camera: &Camera, list: &[HostEntry], now: SystemTime) -> Result<()> {
    let ui = &camera.ui;
    let window = ui.window();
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
    // Updated in place, as the app does, so changed controls animate.
    let section_rows: Rc<VecModel<SettingRow>> = Rc::new(VecModel::default());
    let device_rows: Rc<VecModel<SettingRow>> = Rc::new(VecModel::default());
    ui.set_section_rows(ModelRc::from(Rc::clone(&section_rows)));
    ui.set_device_rows(ModelRc::from(Rc::clone(&device_rows)));
    ui.set_sections(ModelRc::from(Rc::new(VecModel::from(pages::links(
        &settings, &system,
    )))));

    for light in [false, true] {
        let theme = if light { "light" } else { "dark" };
        ui.global::<Theme>().set_light(light);
        window.set_size(slint::LogicalSize::new(camera.width, DEFAULT_HEIGHT));
        ui.set_page(Page::Settings);
        camera.settled(&format!("{theme}-settings"))?;
        if !light {
            ui.set_page_notice(
                "Could not open C:\\Users\\Sam\\AppData\\Roaming\\deskstream\\settings.json: \
                 there is no app to open it with"
                    .into(),
            );
            camera.settled("dark-settings-notice")?;
            ui.set_page_notice("".into());
            // Halfway through a section's page sliding in.
            ui.set_section_title(Section::General.title().into());
            ui.set_section_purpose(Section::General.purpose().into());
            update(
                &section_rows,
                pages::rows(Section::General, &settings, &system),
            );
            ui.set_page(Page::Section);
            ui.window().take_snapshot()?;
            camera.advance(Duration::from_millis(90));
            camera.save("motion-page-entering")?;
            camera.advance(SETTLE);
        }
        for section in Section::ALL {
            if section == Section::Host {
                continue;
            }
            ui.set_page(Page::Section);
            ui.set_section_title(section.title().into());
            ui.set_section_purpose(section.purpose().into());
            update(&section_rows, pages::rows(section, &settings, &system));
            ui.set_open_select("".into());
            let slug = section.title().to_lowercase().replace(' ', "-");
            camera.settled(&format!("{theme}-{slug}"))?;
        }
        host_pages(camera, &settings, &system, theme)?;
        ui.set_section_title(Section::Video.title().into());
        ui.set_section_purpose(Section::Video.purpose().into());
        update(
            &section_rows,
            pages::rows(Section::Video, &settings, &system),
        );
        if !light {
            // Halfway through the options unrolling, and through the pill sliding to another
            // choice.
            ui.set_open_select("format".into());
            camera.advance(Duration::from_millis(80));
            camera.save("motion-select-opening")?;
            camera.advance(SETTLE);
            ui.set_open_select("".into());
            let mut latency = settings.clone();
            pages::apply(
                &mut latency,
                &system,
                Target::Every,
                "mode",
                Change::Chosen(1),
            )
            .map_err(|error| anyhow::anyhow!(error))?;
            update(
                &section_rows,
                pages::rows(Section::Video, &latency, &system),
            );
            camera.advance(Duration::from_millis(70));
            camera.save("motion-pill-sliding")?;
            update(
                &section_rows,
                pages::rows(Section::Video, &settings, &system),
            );
            camera.advance(SETTLE);
        }
        ui.set_open_select("format".into());
        camera.settled(&format!("{theme}-video-format-open"))?;
        ui.set_open_select("".into());
        ui.set_page_notice("Enter a bitrate from 2 to 500 Mb/s, or leave it empty.".into());
        camera.settled(&format!("{theme}-video-notice"))?;
        ui.set_page_notice("".into());

        // A device with a nickname and its own format, bitrate and sound.
        let rows: Vec<HostRow> = list
            .iter()
            .map(|entry| {
                let fingerprint = entry.known.fingerprint;
                let mut row = entry.row(now);
                row.name = settings.display_name(fingerprint, &row.name).into();
                row.overrides = pages::overrides(&settings, fingerprint).into();
                row
            })
            .collect();
        ui.set_hosts(ModelRc::from(Rc::new(VecModel::from(rows))));
        ui.set_notice("".into());
        ui.set_page(Page::Hosts);
        ui.set_selected(1);
        camera.settled(&format!("{theme}-card"))?;
        // The widest second line a card can have: the longest stream line beside the longest
        // action, at the widths the window can take.
        let mut widest: Vec<HostRow> = list.iter().map(|entry| entry.row(now)).collect();
        widest[1].format = "HEVC 4:4:4 10-bit · 5120×2880 · 120 Hz".into();
        widest[1].action = "Pair again".into();
        widest[1].action_glyph = deskstream_launcher::ui::Glyph::Link;
        widest[1].overrides = pages::overrides(&settings, studio).into();
        ui.set_hosts(ModelRc::from(Rc::new(VecModel::from(widest))));
        for width in [360.0, 420.0, 480.0, DEFAULT_WIDTH] {
            window.set_size(slint::LogicalSize::new(width, DEFAULT_HEIGHT));
            camera.settled(&format!("{theme}-card-{width}"))?;
        }
        window.set_size(slint::LogicalSize::new(camera.width, DEFAULT_HEIGHT));

        ui.set_page(Page::Device);
        ui.set_device_title("Studio".into());
        ui.set_device_name("Mac Studio".into());
        ui.set_device_nickname("Studio".into());
        ui.set_device_purpose(
            "Mac Studio at 192.168.1.31. What you set here replaces Settings for this device \
             only; the arrow puts one back."
                .into(),
        );
        update(&device_rows, pages::device_rows(&settings, studio));
        camera.settled(&format!("{theme}-device"))?;
        // A choice too wide for its segments, shown as a select and opened.
        ui.set_open_select("device-made".into());
        camera.settled(&format!("{theme}-device-made-open"))?;
        ui.set_open_select("".into());
    }
    ui.global::<Theme>().set_light(false);
    Ok(())
}

fn host_pages(camera: &Camera, settings: &Settings, system: &System, theme: &str) -> Result<()> {
    let ui = &camera.ui;
    let paired_clients: Rc<VecModel<PairedClientRow>> = Rc::new(VecModel::default());
    let host_rows: Rc<VecModel<SettingRow>> = Rc::new(VecModel::default());
    ui.set_paired_clients(ModelRc::from(Rc::clone(&paired_clients)));
    ui.set_host_rows(ModelRc::from(Rc::clone(&host_rows)));
    ui.set_host_default_name("Mac Pro".into());
    ui.set_host_name("".into());
    ui.set_host_return_page(Page::Settings);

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

    let apply_state =
        |state: &HostViewState, shown: &[PairedClient], active: Option<Fingerprint>| {
            let (badge, badge_tone) = state.header_badge();
            let (status, status_tone, detail) = state.status_card();
            ui.set_host_badge(badge.into());
            ui.set_host_badge_tone(badge_tone);
            ui.set_host_enabled(state.enabled);
            ui.set_host_running(state.running);
            ui.set_host_status(status.into());
            ui.set_host_status_tone(status_tone);
            ui.set_host_detail(detail.into());
            ui.set_host_address(state.address.clone().into());
            ui.set_host_session_client(state.session_client.as_deref().unwrap_or_default().into());
            ui.set_host_pin(state.pairing_pin.as_deref().unwrap_or_default().into());
            ui.set_host_pin_countdown(state.countdown_text().into());
            update(&paired_clients, host_ui::paired_client_rows(shown, active));
            update(
                &host_rows,
                pages::host_rows(settings, system.mac_keep_displays),
            );
        };

    // Host off.
    ui.set_is_macos(true);
    ui.set_perm_screen_recording(true);
    ui.set_perm_accessibility(true);
    apply_state(&HostViewState::default(), &clients, None);
    ui.set_page(Page::Host);
    camera.settled(&format!("{theme}-host-off"))?;

    // Host listening on macOS with one paired device (no PIN, and with PIN open).
    let idle = HostViewState {
        enabled: true,
        running: true,
        address: "192.0.2.21".into(),
        ..HostViewState::default()
    };
    apply_state(&idle, &clients[..1], None);
    camera.settled(&format!("{theme}-host-mac"))?;

    let listening = HostViewState {
        enabled: true,
        running: true,
        address: "192.0.2.21".into(),
        pairing_pin: Some("482 915".into()),
        pairing_remaining_secs: Some(107),
        ..HostViewState::default()
    };
    apply_state(&listening, &clients[..1], None);
    camera.settled(&format!("{theme}-host-mac-pin"))?;

    // Host listening with two paired clients and open pairing PIN.
    apply_state(&listening, &clients, None);
    camera.settled(&format!("{theme}-host-pairing"))?;

    // Host streaming to a connected client.
    let streaming = HostViewState {
        enabled: true,
        running: true,
        address: "192.0.2.21".into(),
        session_client: Some("Office PC".into()),
        ..HostViewState::default()
    };
    apply_state(&streaming, &clients, Some(fp1));
    camera.settled(&format!("{theme}-host-streaming"))?;

    // Home page with the quiet Hosting pill in the header.
    apply_state(&idle, &clients, None);
    ui.set_page(Page::Hosts);
    camera.settled(&format!("{theme}-home-hosting"))?;

    // Guided Mac start flow: role choice, partial permissions, all permissions granted, ready.
    ui.set_is_macos(true);
    ui.set_setup_device_noun("Mac".into());
    ui.set_setup_first_run(true);
    ui.set_page(Page::Setup);
    ui.set_setup_step(SetupStep::Role);
    camera.settled(&format!("{theme}-setup-role"))?;
    ui.set_page_notice("Could not read launcher.json. Invalid JSON at line 1.".into());
    camera.settled(&format!("{theme}-setup-notice"))?;
    ui.set_page_notice("".into());

    ui.set_setup_step(SetupStep::Permissions);
    ui.set_perm_screen_recording(true);
    ui.set_perm_accessibility(false);
    ui.set_perm_blackhole(false);
    camera.settled(&format!("{theme}-setup-perms-partial"))?;

    ui.set_perm_accessibility(true);
    camera.settled(&format!("{theme}-setup-perms-ready"))?;

    apply_state(&listening, &clients, None);
    ui.set_page(Page::Setup);
    ui.set_setup_step(SetupStep::Ready);
    camera.settled(&format!("{theme}-setup-ready"))?;

    // Reset badge so subsequent snapshots match the original client-only header.
    ui.set_is_macos(false);
    apply_state(&HostViewState::default(), &clients, None);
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
