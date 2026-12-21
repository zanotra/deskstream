//! The settings pages: each section's rows and a device's own rows from the settings file, and
//! each change on them back into it. Windows supplies what the file does not keep: whether the
//! launcher starts at sign-in, and the sound devices to choose from.

use deskstream_client::settings::{
    self, AudioDevice, Bitrate, Close, ConnectWindows, Corner, Detail, DeviceList, DeviceSettings,
    Format, FrameRate, Made, Mode, OnOpen, Settings, SoundDelay, Theme,
};
use deskstream_net::identity::Fingerprint;
use deskstream_proto::control::{MAX_STREAMS, VideoFormat};

use crate::ui::{Control, SectionLink, SettingRow};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    General,
    Host,
    Video,
    Sound,
    Input,
    Session,
    Displays,
    Overlay,
    Sharing,
}

impl Section {
    pub const ALL: [Self; 9] = [
        Self::General,
        Self::Host,
        Self::Video,
        Self::Sound,
        Self::Input,
        Self::Session,
        Self::Displays,
        Self::Overlay,
        Self::Sharing,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Host => "Host",
            Self::Video => "Video",
            Self::Sound => "Sound",
            Self::Input => "Keyboard",
            Self::Session => "Session",
            Self::Displays => "Displays",
            Self::Overlay => "Stats overlay",
            Self::Sharing => "Clipboard and files",
        }
    }

    pub fn purpose(self) -> &'static str {
        match self {
            Self::General => "How deskstream starts, where it waits and how it looks.",
            Self::Host => "Share this computer's screen, sound and input with paired devices.",
            Self::Video => "What the device sends. Changes apply from the next session.",
            Self::Sound => {
                "The device's sound on this PC, and this PC's microphone on the device. Changes \
                 apply from the next session."
            }
            Self::Input => {
                "How this PC's keys reach the device. Changes apply from the next session."
            }
            Self::Session => "What the device does around a session.",
            Self::Displays => {
                "Desktops a Mac makes for each session, which go when it ends, and the windows a \
                 session opens. Changes apply from the next session."
            }
            Self::Overlay => {
                "Latency and frame rate over the picture. Ctrl+Alt+Shift+S shows or hides it."
            }
            Self::Sharing => "What crosses between this PC and the device while a session runs.",
        }
    }
}

/// What the OS or live host runtime keeps rather than the settings file.
#[derive(Clone, Debug, Default)]
pub struct System {
    pub start_at_sign_in: bool,
    pub speakers: DeviceList,
    pub microphones: DeviceList,
    /// Live summary for the Host section row on Settings, e.g. `"Listening on 192.0.2.21"`.
    pub host_summary: String,
    /// Whether this computer is a Mac whose host can keep virtual displays.
    pub mac_keep_displays: bool,
}

/// Which settings a change is to: every device's, or one device's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Every,
    Device(Fingerprint),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Toggled(bool),
    Chosen(i32),
    Entered(String),
    Reset,
}

/// What a change asks of the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The settings changed: save them.
    Changed,
    /// Turn starting at sign-in on or off, which Windows keeps.
    StartAtSignIn(bool),
    Unchanged,
}

/// A choice's options in the order shown, each with the value it stands for.
type Options<T> = &'static [(T, &'static str)];

const EVERY: &str = "Same as every device";
const FRAME_RATES: [u32; 3] = [60, 120, 240];
const CLOSE: Options<Close> = &[
    (Close::Tray, "Keeps it in the tray"),
    (Close::Quit, "Quits deskstream"),
];
const THEMES: Options<Theme> = &[
    (Theme::System, "Follow Windows"),
    (Theme::Light, "Light"),
    (Theme::Dark, "Dark"),
];
const ON_OPEN: Options<OnOpen> = &[
    (OnOpen::ShowDevices, "Show your devices"),
    (OnOpen::ConnectLast, "Connect to the last device"),
];
const MODES: Options<Mode> = &[
    (Mode::Quality, "Highest quality"),
    (Mode::Latency, "Lowest latency"),
];
const DEVICE_MODES: Options<Option<Mode>> = &[
    (None, EVERY),
    (Some(Mode::Quality), "Highest quality"),
    (Some(Mode::Latency), "Lowest latency"),
];
const DELAYS: Options<SoundDelay> = &[
    (SoundDelay::Lowest, "Lowest"),
    (SoundDelay::Steadier, "Steadier"),
];
const IDLE_MINUTES: Options<Option<u32>> = &[
    (None, "Never"),
    (Some(15), "15 min"),
    (Some(30), "30 min"),
    (Some(60), "1 hour"),
];
const CORNERS: Options<Corner> = &[
    (Corner::TopLeft, "Top left"),
    (Corner::TopRight, "Top right"),
    (Corner::BottomLeft, "Bottom left"),
    (Corner::BottomRight, "Bottom right"),
];
const DETAILS: Options<Detail> = &[(Detail::Compact, "Compact"), (Detail::Full, "Full")];
const DEVICE_ON_OFF: Options<Option<bool>> =
    &[(None, EVERY), (Some(true), "On"), (Some(false), "Off")];
const MADE: Options<Made> = &[
    (Made::Off, "None"),
    (Made::PerMonitor, "One for each monitor"),
    (Made::Count, "A set number"),
];
const DEVICE_MADE: Options<Option<Made>> = &[
    (None, EVERY),
    (Some(Made::Off), "None"),
    (Some(Made::PerMonitor), "One for each monitor"),
    (Some(Made::Count), "The set number in Displays"),
];
const WINDOWS: Options<ConnectWindows> = &[
    (ConnectWindows::One, "One"),
    (ConnectWindows::Each, "One for each display"),
    (ConnectWindows::Count, "A set number"),
];
const DEVICE_WINDOWS: Options<Option<ConnectWindows>> = &[
    (None, EVERY),
    (Some(ConnectWindows::One), "One"),
    (Some(ConnectWindows::Each), "One for each display"),
    (Some(ConnectWindows::Count), "The set number in Displays"),
];
/// A set number of windows: more than the session's own, as many as a session streams.
const WINDOW_COUNTS: [u32; 3] = [2, 3, 4];
const _: () = assert!(WINDOW_COUNTS[WINDOW_COUNTS.len() - 1] as usize == MAX_STREAMS);
const MADE_COUNTS: [u32; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
const MADE_SIZES: [(u32, u32); 5] = [
    (1280, 720),
    (1920, 1080),
    (2560, 1440),
    (3440, 1440),
    (3840, 2160),
];
const MADE_RATES: [u32; 4] = [60, 120, 144, 240];

/// The index page: each section and its values in a few words.
pub fn links(settings: &Settings, system: &System) -> Vec<SectionLink> {
    Section::ALL
        .iter()
        .map(|section| SectionLink {
            title: section.title().into(),
            summary: summary(*section, settings, system),
        })
        .collect()
}

fn summary(section: Section, settings: &Settings, system: &System) -> String {
    let parts: Vec<String> = match section {
        Section::General => vec![
            if system.start_at_sign_in {
                "Starts at sign-in"
            } else {
                "Starts when opened"
            }
            .into(),
            match settings.general.close {
                Close::Tray => "Stays in the tray",
                Close::Quit => "Quits when closed",
            }
            .into(),
            match settings.general.theme {
                Theme::System => "Follows Windows",
                Theme::Light => "Light",
                Theme::Dark => "Dark",
            }
            .into(),
        ],
        Section::Host => vec![if !system.host_summary.is_empty() {
            system.host_summary.clone()
        } else if settings.host.enabled {
            "On".into()
        } else {
            "Off".into()
        }],
        Section::Video => {
            let video = &settings.video;
            let mut parts = vec![label(MODES, video.mode).to_owned()];
            if video.format != Format::Auto {
                parts.push(format_name(video.format));
            }
            if video.bitrate != Bitrate::Auto {
                parts.push(bitrate_name(video.bitrate));
            }
            parts.push(match video.frame_rate {
                FrameRate::Display => "Display's rate".into(),
                FrameRate::Limit(fps) => format!("Up to {fps} fps"),
            });
            parts
        }
        Section::Sound => vec![
            if settings.sound.play {
                "Device's sound on"
            } else {
                "Device's sound off"
            }
            .into(),
            if settings.sound.microphone {
                "Microphone on"
            } else {
                "Microphone off"
            }
            .into(),
            match settings.sound.delay {
                SoundDelay::Lowest => "Lowest delay",
                SoundDelay::Steadier => "Steadier",
            }
            .into(),
        ],
        Section::Input => vec![
            if settings.input.swap_command_control {
                "Command and Control swapped"
            } else {
                "Keys as they sit"
            }
            .into(),
        ],
        Section::Session => vec![
            if settings.session.lock_when_ended {
                "Locks when it ends"
            } else {
                "Stays unlocked"
            }
            .into(),
            match settings.session.idle_timeout_minutes {
                None => "No idle timeout".into(),
                Some(minutes) => format!("Ends after {} idle", minutes_name(minutes)),
            },
            if settings.window.menu_button {
                "Menu button"
            } else {
                "No menu button"
            }
            .into(),
        ],
        Section::Displays => {
            let mut parts = vec![made_name(settings.displays.made, settings)];
            match settings.displays.windows {
                ConnectWindows::One => {}
                ConnectWindows::Each => parts.push("A window for each display".into()),
                ConnectWindows::Count => {
                    parts.push(format!("{} windows", settings.displays.window_count));
                }
            }
            parts
        }
        Section::Overlay => vec![
            if settings.overlay.at_start {
                "Shown at start"
            } else {
                "Hidden at start"
            }
            .into(),
            label(CORNERS, settings.overlay.corner).into(),
            label(DETAILS, settings.overlay.detail).into(),
        ],
        Section::Sharing => vec![
            if settings.sharing.clipboard {
                "Clipboard shared"
            } else {
                "Clipboard not shared"
            }
            .into(),
        ],
    };
    parts.join(" · ")
}

/// A section's rows as the settings and the OS have them.
pub fn rows(section: Section, settings: &Settings, system: &System) -> Vec<SettingRow> {
    match section {
        Section::Host => host_rows(settings, system.mac_keep_displays),
        Section::General => vec![
            toggle(
                "start-at-sign-in",
                "Start when you sign in",
                "Keep deskstream in the tray so your devices are a click away.",
                system.start_at_sign_in,
            ),
            choose(
                "close",
                "Closing the window",
                "",
                CLOSE,
                settings.general.close,
            ),
            choose("theme", "Theme", "", THEMES, settings.general.theme),
            choose(
                "on-open",
                "When deskstream opens",
                "Connecting waits until the last device answers.",
                ON_OPEN,
                settings.general.on_open,
            ),
        ],
        Section::Video => {
            let video = &settings.video;
            let mut frame_rates = vec!["Display's rate".to_owned()];
            frame_rates.extend(FRAME_RATES.iter().map(u32::to_string));
            let fps = match video.frame_rate {
                FrameRate::Display => 0,
                FrameRate::Limit(fps) => match FRAME_RATES.iter().position(|rate| *rate == fps) {
                    Some(index) => index + 1,
                    // Set in the file to a rate not offered here: shown as it is.
                    None => {
                        frame_rates.push(fps.to_string());
                        frame_rates.len() - 1
                    }
                },
            };
            vec![
                choose(
                    "mode",
                    "Mode",
                    "Highest quality streams up to 3840×2160 at 60 fps. Lowest latency streams \
                     up to 2304×1296 at the display's rate in HEVC 4:2:0, with softer coloured \
                     text.",
                    MODES,
                    video.mode,
                ),
                select(
                    "format",
                    "Format",
                    "Auto sends what the video mode does.",
                    format_options(),
                    format_index(video.format),
                ),
                number(
                    "bitrate",
                    "Maximum bitrate",
                    "Empty sends what the device picks for the size and frame rate.",
                    match video.bitrate {
                        Bitrate::Auto => String::new(),
                        Bitrate::Limit(mbps) => mbps.to_string(),
                    },
                    "Auto",
                ),
                choice(
                    "fps",
                    "Frame rate limit",
                    "The device never sends faster than this display shows.",
                    &frame_rates,
                    fps,
                ),
                toggle(
                    "vsync",
                    "Wait for the display's refresh",
                    "Stops tearing, but adds up to one refresh of delay.",
                    video.vsync,
                ),
            ]
        }
        Section::Sound => {
            let sound = &settings.sound;
            let (speakers, speaker) = devices(&system.speakers, &sound.speaker);
            let (microphones, microphone) = devices(&system.microphones, &sound.microphone_device);
            vec![
                toggle(
                    "sound",
                    "Play the device's sound",
                    "Ctrl+Alt+Shift+M mutes it during a session.",
                    sound.play,
                ),
                select("speaker", "Speaker", "", speakers, speaker),
                toggle(
                    "microphone",
                    "Send this PC's microphone",
                    "On a Mac, apps hear it as BlackHole 2ch. Ctrl+Alt+Shift+N mutes it during a \
                     session.",
                    sound.microphone,
                ),
                select(
                    "microphone-device",
                    "Microphone",
                    "",
                    microphones,
                    microphone,
                ),
                choose(
                    "delay",
                    "Sound delay",
                    "Steadier queues 20 ms more, for Wi-Fi or a busy network.",
                    DELAYS,
                    sound.delay,
                ),
            ]
        }
        Section::Input => vec![toggle(
            "swap",
            "Swap Command and Control",
            "On a Mac, Ctrl then acts as Command and the Windows key as Control.",
            settings.input.swap_command_control,
        )],
        Section::Session => vec![
            toggle(
                "lock",
                "Lock the device when a session ends",
                "A Mac locks its screen. A Windows device stays as it is for now.",
                settings.session.lock_when_ended,
            ),
            choose(
                "idle",
                "End an idle session",
                "After this long without a key press, click or pointer move.",
                IDLE_MINUTES,
                settings.session.idle_timeout_minutes,
            ),
            toggle(
                "menu",
                "Session menu button",
                "A small button at the top of the session window opens its controls. \
                 Ctrl+Alt+Shift+Space opens them too.",
                settings.window.menu_button,
            ),
        ],
        Section::Displays => {
            let displays = &settings.displays;
            let mut rows = vec![choose(
                "made",
                "Make displays at connect",
                "One for each monitor matches each monitor's size and refresh rate. A Windows \
                 device cannot make displays. Ctrl+Alt+Shift+0 makes one for this monitor \
                 during a session.",
                MADE,
                displays.made,
            )];
            if displays.made == Made::Count {
                let (sizes, size) = offered(
                    MADE_SIZES
                        .iter()
                        .map(|(width, height)| format!("{width}x{height}")),
                    MADE_SIZES
                        .iter()
                        .position(|size| *size == (displays.width, displays.height)),
                    format!("{}x{}", displays.width, displays.height),
                );
                let (rates, rate) = offered(
                    MADE_RATES.iter().map(|hz| format!("{hz} Hz")),
                    MADE_RATES.iter().position(|hz| *hz == displays.refresh_hz),
                    format!("{} Hz", displays.refresh_hz),
                );
                let (counts, count) = offered(
                    MADE_COUNTS.iter().map(u32::to_string),
                    MADE_COUNTS
                        .iter()
                        .position(|count| *count == displays.count),
                    displays.count.to_string(),
                );
                rows.extend([
                    choice("made-count", "How many", "", &counts, count),
                    choice(
                        "made-size",
                        "Size",
                        "In points: at two pixels per point when the Mac can, for sharp text.",
                        &sizes,
                        size,
                    ),
                    choice("made-refresh", "Refresh rate", "", &rates, rate),
                ]);
            }
            rows.push(choose(
                "windows",
                "Windows at connect",
                "Each shows a display made at connect, or the device's own when none are made, \
                 filling this PC's other monitors first. Up to 4. Ctrl+Alt+Shift+W, or the window \
                 icon by a display in the session menu, opens another.",
                WINDOWS,
                displays.windows,
            ));
            if displays.windows == ConnectWindows::Count {
                let (counts, count) = offered(
                    WINDOW_COUNTS.iter().map(u32::to_string),
                    WINDOW_COUNTS
                        .iter()
                        .position(|count| *count == displays.window_count),
                    displays.window_count.to_string(),
                );
                rows.push(choice(
                    "window-count",
                    "How many windows",
                    "The session's own included.",
                    &counts,
                    count,
                ));
            }
            rows
        }
        Section::Overlay => vec![
            toggle(
                "stats",
                "Show at session start",
                "",
                settings.overlay.at_start,
            ),
            choose("corner", "Corner", "", CORNERS, settings.overlay.corner),
            choose(
                "detail",
                "Detail",
                "Compact is one line: frame rate, bitrate, latency and round trip.",
                DETAILS,
                settings.overlay.detail,
            ),
            toggle(
                "warnings",
                "Warn about trouble",
                "Names network or performance trouble over the picture, even with the overlay \
                 hidden.",
                settings.overlay.warnings,
            ),
        ],
        Section::Sharing => vec![toggle(
            "clipboard",
            "Share the clipboard",
            "Copy on one machine and paste on the other, from the next session. \
             Ctrl+Alt+Shift+C turns it off or on in a session, and the device can refuse it.",
            settings.sharing.clipboard,
        )],
    }
}

/// A device's own rows: each says what every device has, and whether this one differs.
pub fn device_rows(settings: &Settings, fingerprint: Fingerprint) -> Vec<SettingRow> {
    let own = settings.device(fingerprint);
    let every = |value: String| format!("Every device: {value}");
    let mut mode = choose(
        "device-mode",
        "Mode",
        &every(label(MODES, settings.video.mode).to_lowercase()),
        DEVICE_MODES,
        own.mode,
    );
    mode.overridden = own.mode.is_some();
    // The device's own Auto differs from following every device, which may name a format.
    let mut formats = vec![EVERY.to_owned()];
    formats.extend(format_options());
    let mut format = select(
        "device-format",
        "Format",
        &every(format_name(settings.video.format)),
        formats,
        own.format.map_or(0, |format| format_index(format) + 1),
    );
    format.overridden = own.format.is_some();
    let mut bitrate = number(
        "device-bitrate",
        "Maximum bitrate",
        &match settings.video.bitrate {
            Bitrate::Auto => every(bitrate_name(Bitrate::Auto)),
            limit => format!(
                "{}. Auto lets the device choose.",
                every(bitrate_name(limit))
            ),
        },
        match own.bitrate {
            None => String::new(),
            Some(Bitrate::Auto) => "Auto".into(),
            Some(Bitrate::Limit(mbps)) => mbps.to_string(),
        },
        "Same",
    );
    bitrate.overridden = own.bitrate.is_some();
    let mut sound = choose(
        "device-sound",
        "Device's sound",
        &every(if settings.sound.play { "on" } else { "off" }.into()),
        DEVICE_ON_OFF,
        own.sound,
    );
    sound.overridden = own.sound.is_some();
    let mut swap = choose(
        "device-swap",
        "Swap Command and Control",
        &every(
            if settings.input.swap_command_control {
                "on"
            } else {
                "off"
            }
            .into(),
        ),
        DEVICE_ON_OFF,
        own.swap_command_control,
    );
    swap.overridden = own.swap_command_control.is_some();
    let mut made = choose(
        "device-made",
        "Make displays at connect",
        &every(made_name(settings.displays.made, settings)),
        DEVICE_MADE,
        own.made,
    );
    made.overridden = own.made.is_some();
    let mut windows = choose(
        "device-windows",
        "Windows at connect",
        &every(windows_name(settings.displays.windows, settings)),
        DEVICE_WINDOWS,
        own.windows,
    );
    windows.overridden = own.windows.is_some();
    vec![mode, format, bitrate, sound, swap, made, windows]
}

fn windows_name(windows: ConnectWindows, settings: &Settings) -> String {
    match windows {
        ConnectWindows::One => "one window".into(),
        ConnectWindows::Each => "a window for each display".into(),
        ConnectWindows::Count => format!("{} windows", settings.displays.window_count),
    }
}

/// Whether the row `id` is one of a device's own, from [`device_rows`].
pub fn is_device_row(id: &str) -> bool {
    id.starts_with("device-")
}

/// The line a device's card shows when it has settings of its own, or empty.
pub fn overrides(settings: &Settings, fingerprint: Fingerprint) -> String {
    let own = settings.device(fingerprint);
    let mut parts = Vec::new();
    if let Some(mode) = own.mode {
        parts.push(label(MODES, mode).to_lowercase());
    }
    if let Some(format) = own.format {
        parts.push(format_name(format));
    }
    if let Some(bitrate) = own.bitrate {
        parts.push(bitrate_name(bitrate));
    }
    if let Some(sound) = own.sound {
        parts.push(if sound { "sound on" } else { "sound off" }.into());
    }
    if let Some(swap) = own.swap_command_control {
        parts.push(
            if swap {
                "Command and Control swapped"
            } else {
                "keys as they sit"
            }
            .into(),
        );
    }
    if let Some(made) = own.made {
        parts.push(match made {
            Made::Off => "no made displays".into(),
            Made::PerMonitor => "a made display per monitor".into(),
            Made::Count => format!("{} made displays", settings.displays.count),
        });
    }
    if let Some(windows) = own.windows {
        parts.push(windows_name(windows, settings));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("Own settings: {}", parts.join(", "))
}

/// Applies a change to the row `id`. An Err is the reason it cannot, in words for the page.
pub fn apply(
    settings: &mut Settings,
    system: &System,
    target: Target,
    id: &str,
    change: Change,
) -> Result<Outcome, String> {
    let before = settings.clone();
    let outcome = match target {
        Target::Every => apply_every(settings, system, id, change)?,
        Target::Device(fingerprint) => {
            let mut own = settings.device(fingerprint);
            apply_device(&mut own, id, change)?;
            settings.set_device(fingerprint, own);
            Outcome::Changed
        }
    };
    Ok(match outcome {
        Outcome::Changed if *settings == before => Outcome::Unchanged,
        outcome => outcome,
    })
}

fn apply_every(
    settings: &mut Settings,
    system: &System,
    id: &str,
    change: Change,
) -> Result<Outcome, String> {
    match (id, change) {
        ("start-at-sign-in", Change::Toggled(on)) => return Ok(Outcome::StartAtSignIn(on)),
        ("close", Change::Chosen(index)) => settings.general.close = chosen(index, CLOSE)?,
        ("theme", Change::Chosen(index)) => settings.general.theme = chosen(index, THEMES)?,
        ("on-open", Change::Chosen(index)) => settings.general.on_open = chosen(index, ON_OPEN)?,
        ("mode", Change::Chosen(index)) => settings.video.mode = chosen(index, MODES)?,
        ("format", Change::Chosen(index)) => settings.video.format = format_at(index)?,
        ("bitrate", Change::Entered(text)) => {
            settings.video.bitrate = match text.trim() {
                "" => Bitrate::Auto,
                text if text.eq_ignore_ascii_case("auto") => Bitrate::Auto,
                text => Bitrate::Limit(bitrate(text, "or leave it empty")?),
            };
        }
        ("fps", Change::Chosen(index)) => {
            settings.video.frame_rate = match usize::try_from(index) {
                Ok(0) => FrameRate::Display,
                Ok(index) => match FRAME_RATES.get(index - 1) {
                    Some(fps) => FrameRate::Limit(*fps),
                    // The rate from the file, shown last: kept as it is.
                    None => settings.video.frame_rate,
                },
                Err(_) => return Err(format!("there is no frame rate {index}")),
            };
        }
        ("vsync", Change::Toggled(on)) => settings.video.vsync = on,
        ("sound", Change::Toggled(on)) => settings.sound.play = on,
        ("speaker", Change::Chosen(index)) => {
            settings.sound.speaker = device_at(&system.speakers, &settings.sound.speaker, index)?;
        }
        ("microphone", Change::Toggled(on)) => settings.sound.microphone = on,
        ("microphone-device", Change::Chosen(index)) => {
            settings.sound.microphone_device = device_at(
                &system.microphones,
                &settings.sound.microphone_device,
                index,
            )?;
        }
        ("delay", Change::Chosen(index)) => settings.sound.delay = chosen(index, DELAYS)?,
        ("swap", Change::Toggled(on)) => settings.input.swap_command_control = on,
        ("lock", Change::Toggled(on)) => settings.session.lock_when_ended = on,
        ("menu", Change::Toggled(on)) => settings.window.menu_button = on,
        ("idle", Change::Chosen(index)) => {
            settings.session.idle_timeout_minutes = chosen(index, IDLE_MINUTES)?;
        }
        ("stats", Change::Toggled(on)) => settings.overlay.at_start = on,
        ("corner", Change::Chosen(index)) => settings.overlay.corner = chosen(index, CORNERS)?,
        ("detail", Change::Chosen(index)) => settings.overlay.detail = chosen(index, DETAILS)?,
        ("warnings", Change::Toggled(on)) => settings.overlay.warnings = on,
        ("made", Change::Chosen(index)) => settings.displays.made = chosen(index, MADE)?,
        ("windows", Change::Chosen(index)) => settings.displays.windows = chosen(index, WINDOWS)?,
        // As with made-count, a number from the file stays as it is.
        ("window-count", Change::Chosen(index)) => {
            if let Ok(count) = pick(index, &WINDOW_COUNTS) {
                settings.displays.window_count = count;
            }
        }
        // The value from the file, listed last when it is not one offered, stays as it is.
        ("made-count", Change::Chosen(index)) => {
            if let Ok(count) = pick(index, &MADE_COUNTS) {
                settings.displays.count = count;
            }
        }
        ("made-size", Change::Chosen(index)) => {
            if let Ok((width, height)) = pick(index, &MADE_SIZES) {
                (settings.displays.width, settings.displays.height) = (width, height);
            }
        }
        ("made-refresh", Change::Chosen(index)) => {
            if let Ok(hz) = pick(index, &MADE_RATES) {
                settings.displays.refresh_hz = hz;
            }
        }
        ("clipboard", Change::Toggled(on)) => settings.sharing.clipboard = on,
        ("host-port", Change::Entered(text)) => {
            settings.host.port = match text.trim() {
                "" => deskstream_proto::DEFAULT_PORT,
                text => settings::parse_port(text).ok_or_else(|| {
                    format!(
                        "enter a port from 1 to 65535, or leave it empty for {}",
                        deskstream_proto::DEFAULT_PORT
                    )
                })?,
            };
        }
        ("host-bitrate", Change::Entered(text)) => {
            settings.host.bitrate_mbps = match text.trim() {
                "" => None,
                text if text.eq_ignore_ascii_case("auto") => None,
                text => Some(settings::parse_host_bitrate(text).ok_or_else(|| {
                    format!(
                        "enter a bitrate from {} to {}, or leave it empty for Auto",
                        settings::HOST_BITRATE_MBPS.start(),
                        settings::HOST_BITRATE_MBPS.end()
                    )
                })?),
            };
        }
        ("host-keep-displays", Change::Toggled(on)) => {
            settings.host.keep_made_displays = on;
        }
        (id, change) => return Err(format!("the setting {id} does not take {change:?}")),
    }
    Ok(Outcome::Changed)
}

fn apply_device(own: &mut DeviceSettings, id: &str, change: Change) -> Result<(), String> {
    match (id, change) {
        ("device-mode", Change::Reset) => own.mode = None,
        ("device-mode", Change::Chosen(index)) => own.mode = chosen(index, DEVICE_MODES)?,
        ("device-format", Change::Chosen(0)) | ("device-format", Change::Reset) => {
            own.format = None;
        }
        ("device-format", Change::Chosen(index)) => own.format = Some(format_at(index - 1)?),
        ("device-bitrate", Change::Reset) => own.bitrate = None,
        ("device-bitrate", Change::Entered(text)) => {
            own.bitrate = match text.trim() {
                "" => None,
                text if text.eq_ignore_ascii_case("auto") => Some(Bitrate::Auto),
                text => Some(Bitrate::Limit(bitrate(
                    text,
                    "Auto, or leave it empty for every device's",
                )?)),
            };
        }
        ("device-sound", Change::Reset) => own.sound = None,
        ("device-sound", Change::Chosen(index)) => own.sound = chosen(index, DEVICE_ON_OFF)?,
        ("device-swap", Change::Reset) => own.swap_command_control = None,
        ("device-swap", Change::Chosen(index)) => {
            own.swap_command_control = chosen(index, DEVICE_ON_OFF)?;
        }
        ("device-made", Change::Reset) => own.made = None,
        ("device-made", Change::Chosen(index)) => own.made = chosen(index, DEVICE_MADE)?,
        ("device-windows", Change::Reset) => own.windows = None,
        ("device-windows", Change::Chosen(index)) => {
            own.windows = chosen(index, DEVICE_WINDOWS)?;
        }
        (id, change) => return Err(format!("the setting {id} does not take {change:?}")),
    }
    Ok(())
}

/// Sets a device's nickname; empty puts its own name back.
pub fn rename(settings: &mut Settings, fingerprint: Fingerprint, nickname: &str) -> Outcome {
    let mut own = settings.device(fingerprint);
    let nickname = settings::clean_nickname(nickname);
    if own.nickname == nickname {
        return Outcome::Unchanged;
    }
    own.nickname = nickname;
    settings.set_device(fingerprint, own);
    Outcome::Changed
}

/// Sets the host name shown to connecting devices; empty uses the computer's OS name.
pub fn host_rename(settings: &mut Settings, name: &str) -> Outcome {
    let name = settings::clean_nickname(name);
    if settings.host.name == name {
        return Outcome::Unchanged;
    }
    settings.host.name = name;
    Outcome::Changed
}

/// Rows for the Host page's options section.
pub fn host_rows(settings: &Settings, mac_keep_displays: bool) -> Vec<SettingRow> {
    let mut rows = vec![
        number_with_unit(
            "host-port",
            "Port",
            "UDP port this computer listens on.",
            settings.host.port.to_string(),
            &deskstream_proto::DEFAULT_PORT.to_string(),
            "UDP",
        ),
        number_with_unit(
            "host-bitrate",
            "Maximum bitrate",
            "Cap on video sent from this computer. Leave empty for automatic.",
            settings
                .host
                .bitrate_mbps
                .map(|mbps| mbps.to_string())
                .unwrap_or_default(),
            "Auto",
            "Mb/s",
        ),
    ];
    if mac_keep_displays {
        rows.push(toggle(
            "host-keep-displays",
            "Keep made displays",
            "Displays made for sessions stay after they end, until removed or deskstream quits.",
            settings.host.keep_made_displays,
        ));
    }
    rows
}

fn pick<T: Copy>(index: i32, values: &[T]) -> Result<T, String> {
    usize::try_from(index)
        .ok()
        .and_then(|index| values.get(index))
        .copied()
        .ok_or_else(|| format!("there is no choice {index}"))
}

/// The value of the option at `index`.
fn chosen<T: Copy>(index: i32, options: Options<T>) -> Result<T, String> {
    pick(index, options).map(|(value, _)| value)
}

fn label<T: PartialEq>(options: Options<T>, value: T) -> &'static str {
    options
        .iter()
        .find(|(option, _)| *option == value)
        .map_or("", |(_, label)| label)
}

/// `text` as a bitrate in Mb/s; refused with the range and `otherwise`, what else it may be.
fn bitrate(text: &str, otherwise: &str) -> Result<u32, String> {
    settings::parse_bitrate(text).ok_or_else(|| {
        format!(
            "Enter a bitrate from {} to {} Mb/s, {otherwise}.",
            settings::BITRATE_MBPS.start(),
            settings::BITRATE_MBPS.end()
        )
    })
}

/// "Auto", then every format from the sharpest.
fn format_options() -> Vec<String> {
    std::iter::once("Auto".to_owned())
        .chain(
            VideoFormat::ALL
                .iter()
                .map(|format| format.name().to_owned()),
        )
        .collect()
}

fn format_index(format: Format) -> usize {
    match format {
        Format::Auto => 0,
        Format::Only(only) => {
            VideoFormat::ALL
                .iter()
                .position(|format| *format == only)
                .unwrap_or(0)
                + 1
        }
    }
}

fn format_at(index: i32) -> Result<Format, String> {
    match index {
        0 => Ok(Format::Auto),
        index => pick(index - 1, &VideoFormat::ALL).map(Format::Only),
    }
}

fn format_name(format: Format) -> String {
    match format {
        Format::Auto => "Auto format".into(),
        Format::Only(format) => format.name().into(),
    }
}

fn bitrate_name(bitrate: Bitrate) -> String {
    match bitrate {
        Bitrate::Auto => "Auto bitrate".into(),
        Bitrate::Limit(mbps) => format!("{mbps} Mb/s"),
    }
}

/// What `made` makes, in a few words, with every device's count and shape.
fn made_name(made: Made, settings: &Settings) -> String {
    let displays = &settings.displays;
    match made {
        Made::Off => "No made displays".into(),
        Made::PerMonitor => "One for each monitor".into(),
        Made::Count => format!(
            "{} at {}x{}, {} Hz",
            displays.count, displays.width, displays.height, displays.refresh_hz
        ),
    }
}

/// The options shown, `chosen` among them, or the value from the file added last when it is
/// not one of them.
fn offered(
    options: impl Iterator<Item = String>,
    chosen: Option<usize>,
    from_file: String,
) -> (Vec<String>, usize) {
    let mut options: Vec<String> = options.collect();
    let index = chosen.unwrap_or_else(|| {
        options.push(from_file);
        options.len() - 1
    });
    (options, index)
}

fn minutes_name(minutes: u32) -> String {
    match minutes {
        60 => "1 hour".into(),
        minutes if minutes % 60 == 0 => format!("{} hours", minutes / 60),
        minutes => format!("{minutes} min"),
    }
}

/// The default, then each device Windows has, then a chosen device Windows does not have now.
fn devices(available: &[(String, String)], chosen: &AudioDevice) -> (Vec<String>, usize) {
    let mut options = vec!["Windows default".to_owned()];
    options.extend(available.iter().map(|(_, name)| name.clone()));
    let index = match chosen {
        AudioDevice::Default => 0,
        AudioDevice::Chosen { id, name } => {
            match available.iter().position(|(known, _)| known == id) {
                Some(index) => index + 1,
                None => {
                    options.push(format!("{name} (not connected)"));
                    options.len() - 1
                }
            }
        }
    };
    (options, index)
}

fn device_at(
    available: &[(String, String)],
    chosen: &AudioDevice,
    index: i32,
) -> Result<AudioDevice, String> {
    let index = usize::try_from(index).map_err(|_| format!("there is no device {index}"))?;
    if index == 0 {
        return Ok(AudioDevice::Default);
    }
    match available.get(index - 1) {
        Some((id, name)) => Ok(AudioDevice::Chosen {
            id: id.clone(),
            name: name.clone(),
        }),
        // The chosen device that is not connected, listed last.
        None if index == available.len() + 1 => Ok(chosen.clone()),
        None => Err(format!("there is no device {index}")),
    }
}

fn strings<S: AsRef<str>>(items: &[S]) -> Vec<String> {
    items.iter().map(|item| item.as_ref().to_owned()).collect()
}

fn toggle(id: &str, label: &str, explanation: &str, checked: bool) -> SettingRow {
    SettingRow {
        id: id.into(),
        control: Control::Toggle,
        label: label.into(),
        explanation: explanation.into(),
        checked,
        ..SettingRow::default()
    }
}

fn choice<S: AsRef<str>>(
    id: &str,
    label: &str,
    explanation: &str,
    options: &[S],
    chosen: usize,
) -> SettingRow {
    SettingRow {
        id: id.into(),
        control: Control::Choice,
        label: label.into(),
        explanation: explanation.into(),
        options: strings(options),
        chosen: i32::try_from(chosen).unwrap_or(0),
        ..SettingRow::default()
    }
}

/// A choice among `options`, showing `value`'s.
fn choose<T: PartialEq>(
    id: &str,
    label: &str,
    explanation: &str,
    options: Options<T>,
    value: T,
) -> SettingRow {
    let labels: Vec<&str> = options.iter().map(|(_, label)| *label).collect();
    let index = options
        .iter()
        .position(|(option, _)| *option == value)
        .unwrap_or(0);
    choice(id, label, explanation, &labels, index)
}

fn select(
    id: &str,
    label: &str,
    explanation: &str,
    options: Vec<String>,
    chosen: usize,
) -> SettingRow {
    SettingRow {
        id: id.into(),
        control: Control::Select,
        label: label.into(),
        explanation: explanation.into(),
        value: options.get(chosen).cloned().unwrap_or_default(),
        options,
        chosen: i32::try_from(chosen).unwrap_or(0),
        ..SettingRow::default()
    }
}

fn number(
    id: &str,
    label: &str,
    explanation: &str,
    value: String,
    placeholder: &str,
) -> SettingRow {
    number_with_unit(id, label, explanation, value, placeholder, "Mb/s")
}

fn number_with_unit(
    id: &str,
    label: &str,
    explanation: &str,
    value: String,
    placeholder: &str,
    unit: &str,
) -> SettingRow {
    SettingRow {
        id: id.into(),
        control: Control::Number,
        label: label.into(),
        explanation: explanation.into(),
        value,
        unit: unit.into(),
        placeholder: placeholder.into(),
        ..SettingRow::default()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const STUDIO: Fingerprint = Fingerprint([3; 32]);

    fn system() -> System {
        System {
            start_at_sign_in: true,
            speakers: vec![
                ("{speakers}".into(), "Speakers (Realtek Audio)".into()),
                ("{headphones}".into(), "Headphones (USB Audio)".into()),
            ],
            microphones: vec![("{usb}".into(), "Microphone (USB Audio)".into())],
            ..System::default()
        }
    }

    fn row<'a>(rows: &'a [SettingRow], id: &str) -> &'a SettingRow {
        rows.iter().find(|row| row.id == id).unwrap()
    }

    fn options(row: &SettingRow) -> Vec<String> {
        row.options
            .iter()
            .map(|option| option.to_string())
            .collect()
    }

    /// Every row of every section takes what it offers and shows it back.
    #[test]
    fn each_row_shows_what_was_chosen_on_it() {
        let system = system();
        let mut settings = Settings::default();
        for section in Section::ALL {
            for shown in rows(section, &settings, &system) {
                let id = shown.id.to_string();
                match shown.control {
                    Control::Toggle => {
                        let outcome = apply(
                            &mut settings,
                            &system,
                            Target::Every,
                            &id,
                            Change::Toggled(!shown.checked),
                        )
                        .unwrap();
                        if id == "start-at-sign-in" {
                            assert_eq!(outcome, Outcome::StartAtSignIn(false));
                            continue;
                        }
                        let again = rows(section, &settings, &system);
                        assert_eq!(row(&again, &id).checked, !shown.checked, "{id}");
                    }
                    Control::Choice | Control::Select => {
                        for index in 0..shown.options.len() {
                            let index = i32::try_from(index).unwrap();
                            apply(
                                &mut settings,
                                &system,
                                Target::Every,
                                &id,
                                Change::Chosen(index),
                            )
                            .unwrap();
                            let again = rows(section, &settings, &system);
                            assert_eq!(row(&again, &id).chosen, index, "{id}");
                        }
                    }
                    Control::Number => {
                        apply(
                            &mut settings,
                            &system,
                            Target::Every,
                            &id,
                            Change::Entered(" 45 ".into()),
                        )
                        .unwrap();
                        let again = rows(section, &settings, &system);
                        assert_eq!(row(&again, &id).value, "45", "{id}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_mode_is_its_own_setting_beside_format_and_bitrate() {
        let system = system();
        let mut settings = Settings::default();
        let mode = |settings: &Settings| {
            let rows = rows(Section::Video, settings, &system);
            let mode = row(&rows, "mode");
            (options(mode), mode.chosen)
        };
        assert_eq!(
            mode(&settings),
            (
                vec!["Highest quality".to_owned(), "Lowest latency".into()],
                0
            )
        );
        apply(
            &mut settings,
            &system,
            Target::Every,
            "mode",
            Change::Chosen(1),
        )
        .unwrap();
        assert_eq!(settings.video.mode, Mode::Latency);
        assert_eq!(settings.video.format, Format::Auto, "the format stays Auto");
        apply(
            &mut settings,
            &system,
            Target::Every,
            "bitrate",
            Change::Entered("20".into()),
        )
        .unwrap();
        assert_eq!(mode(&settings).1, 1, "a maximum bitrate leaves the mode");
    }

    #[test]
    fn a_bitrate_out_of_range_is_refused_with_its_bounds() {
        let system = system();
        let mut settings = Settings::default();
        let error = apply(
            &mut settings,
            &system,
            Target::Every,
            "bitrate",
            Change::Entered("9000".into()),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "Enter a bitrate from 2 to 500 Mb/s, or leave it empty."
        );
        assert_eq!(settings, Settings::default());
        apply(
            &mut settings,
            &system,
            Target::Every,
            "bitrate",
            Change::Entered("".into()),
        )
        .unwrap();
        assert_eq!(settings.video.bitrate, Bitrate::Auto);
    }

    #[test]
    fn a_chosen_device_that_is_gone_stays_chosen() {
        let mut system = system();
        let mut settings = Settings::default();
        apply(
            &mut settings,
            &system,
            Target::Every,
            "speaker",
            Change::Chosen(2),
        )
        .unwrap();
        assert_eq!(
            settings.sound.speaker,
            AudioDevice::Chosen {
                id: "{headphones}".into(),
                name: "Headphones (USB Audio)".into()
            }
        );
        system.speakers.pop();
        let rows = rows(Section::Sound, &settings, &system);
        let speaker = row(&rows, "speaker");
        assert_eq!(
            options(speaker),
            [
                "Windows default",
                "Speakers (Realtek Audio)",
                "Headphones (USB Audio) (not connected)"
            ]
        );
        assert_eq!(speaker.chosen, 2);
        assert_eq!(speaker.value, "Headphones (USB Audio) (not connected)");
        let outcome = apply(
            &mut settings,
            &system,
            Target::Every,
            "speaker",
            Change::Chosen(2),
        )
        .unwrap();
        assert_eq!(outcome, Outcome::Unchanged);
        apply(
            &mut settings,
            &system,
            Target::Every,
            "speaker",
            Change::Chosen(0),
        )
        .unwrap();
        assert_eq!(settings.sound.speaker, AudioDevice::Default);
    }

    #[test]
    fn a_device_overrides_and_puts_back_its_own_settings() {
        let system = system();
        let mut settings = Settings::default();
        let device = Target::Device(STUDIO);
        assert_eq!(overrides(&settings, STUDIO), "");
        apply(
            &mut settings,
            &system,
            device,
            "device-format",
            Change::Chosen(5),
        )
        .unwrap();
        apply(
            &mut settings,
            &system,
            device,
            "device-bitrate",
            Change::Entered("40".into()),
        )
        .unwrap();
        apply(
            &mut settings,
            &system,
            device,
            "device-sound",
            Change::Chosen(2),
        )
        .unwrap();
        apply(
            &mut settings,
            &system,
            device,
            "device-swap",
            Change::Chosen(1),
        )
        .unwrap();
        apply(
            &mut settings,
            &system,
            device,
            "device-made",
            Change::Chosen(3),
        )
        .unwrap();
        apply(
            &mut settings,
            &system,
            device,
            "device-windows",
            Change::Chosen(2),
        )
        .unwrap();
        apply(
            &mut settings,
            &system,
            device,
            "device-mode",
            Change::Chosen(2),
        )
        .unwrap();
        assert_eq!(settings.for_device(STUDIO).mode, Mode::Latency);
        assert_eq!(
            overrides(&settings, STUDIO),
            "Own settings: lowest latency, H.264 4:2:0, 40 Mb/s, sound off, Command and Control \
             swapped, 2 made displays, a window for each display"
        );
        assert_eq!(
            row(&device_rows(&settings, STUDIO), "device-mode").explanation,
            "Every device: highest quality"
        );
        assert!(settings.for_device(STUDIO).swap_command_control);
        let rows = device_rows(&settings, STUDIO);
        assert!(rows.iter().all(|row| row.overridden));
        assert_eq!(
            row(&rows, "device-format").explanation,
            "Every device: Auto format"
        );
        assert_eq!(row(&rows, "device-sound").explanation, "Every device: on");
        // Every device's default is the client's own: on for a Mac, off for a PC.
        let every_swap = if settings.input.swap_command_control {
            "on"
        } else {
            "off"
        };
        assert_eq!(
            row(&rows, "device-swap").explanation,
            format!("Every device: {every_swap}")
        );
        assert_eq!(
            row(&rows, "device-made").explanation,
            "Every device: No made displays"
        );
        assert_eq!(
            row(&rows, "device-windows").explanation,
            "Every device: one window"
        );
        assert_eq!(rename(&mut settings, STUDIO, " Studio "), Outcome::Changed);
        assert_eq!(settings.display_name(STUDIO, "Mac Studio"), "Studio");
        for id in [
            "device-mode",
            "device-format",
            "device-bitrate",
            "device-sound",
            "device-swap",
            "device-made",
            "device-windows",
        ] {
            apply(&mut settings, &system, device, id, Change::Reset).unwrap();
        }
        assert_eq!(overrides(&settings, STUDIO), "");
        assert!(
            device_rows(&settings, STUDIO)
                .iter()
                .all(|row| !row.overridden)
        );
        // A device can ask for Auto where every device names a format or a bitrate.
        settings.video.format = Format::Only(VideoFormat::H264);
        settings.video.bitrate = Bitrate::Limit(20);
        apply(
            &mut settings,
            &system,
            device,
            "device-format",
            Change::Chosen(1),
        )
        .unwrap();
        apply(
            &mut settings,
            &system,
            device,
            "device-bitrate",
            Change::Entered("auto".into()),
        )
        .unwrap();
        assert_eq!(
            overrides(&settings, STUDIO),
            "Own settings: Auto format, Auto bitrate"
        );
        for id in ["device-format", "device-bitrate"] {
            apply(&mut settings, &system, device, id, Change::Reset).unwrap();
        }
        settings.video = Settings::default().video;
        assert_eq!(rename(&mut settings, STUDIO, ""), Outcome::Changed);
        assert!(
            settings.devices.is_empty(),
            "nothing is kept for a device like every other"
        );
        // Every device's settings never changed.
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn the_index_sums_up_each_section() {
        let system = system();
        let mut settings = Settings::default();
        settings.session.idle_timeout_minutes = Some(60);
        settings.video.bitrate = Bitrate::Limit(80);
        settings.input.swap_command_control = false;
        let links = links(&settings, &system);
        let summaries: Vec<(String, String)> = links
            .iter()
            .map(|link| (link.title.to_string(), link.summary.to_string()))
            .collect();
        assert_eq!(
            summaries,
            [
                (
                    "General",
                    "Starts at sign-in · Stays in the tray · Follows Windows"
                ),
                ("Host", "Off"),
                ("Video", "Highest quality · 80 Mb/s · Display's rate"),
                ("Sound", "Device's sound on · Microphone off · Lowest delay"),
                ("Keyboard", "Keys as they sit"),
                (
                    "Session",
                    "Stays unlocked · Ends after 1 hour idle · Menu button"
                ),
                ("Displays", "No made displays"),
                ("Stats overlay", "Hidden at start · Top left · Full"),
                ("Clipboard and files", "Clipboard shared"),
            ]
            .map(|(title, summary)| (title.to_owned(), summary.to_owned()))
        );
    }

    #[test]
    fn a_set_number_of_made_displays_shows_its_count_size_and_rate() {
        let system = system();
        let mut settings = Settings::default();
        let ids = |settings: &Settings| -> Vec<String> {
            rows(Section::Displays, settings, &system)
                .iter()
                .map(|row| row.id.to_string())
                .collect()
        };
        assert_eq!(ids(&settings), ["made", "windows"]);
        let every = Target::Every;
        apply(&mut settings, &system, every, "made", Change::Chosen(2)).unwrap();
        assert_eq!(
            ids(&settings),
            ["made", "made-count", "made-size", "made-refresh", "windows"]
        );
        apply(
            &mut settings,
            &system,
            every,
            "made-count",
            Change::Chosen(2),
        )
        .unwrap();
        apply(
            &mut settings,
            &system,
            every,
            "made-size",
            Change::Chosen(2),
        )
        .unwrap();
        apply(
            &mut settings,
            &system,
            every,
            "made-refresh",
            Change::Chosen(3),
        )
        .unwrap();
        assert_eq!(
            summary(Section::Displays, &settings, &system),
            "3 at 2560x1440, 240 Hz"
        );

        // A size set in the file, not one offered, is listed last and kept.
        settings.displays.width = 2000;
        let rows = rows(Section::Displays, &settings, &system);
        let size = row(&rows, "made-size");
        assert_eq!(size.chosen, 5);
        assert_eq!(size.options[5], "2000x1440");
        apply(
            &mut settings,
            &system,
            every,
            "made-size",
            Change::Chosen(5),
        )
        .unwrap();
        assert_eq!(settings.displays.width, 2000);

        apply(&mut settings, &system, every, "made", Change::Chosen(1)).unwrap();
        assert_eq!(ids(&settings), ["made", "windows"]);
        assert_eq!(
            summary(Section::Displays, &settings, &system),
            "One for each monitor"
        );
    }

    #[test]
    fn windows_at_connect_need_no_made_displays_and_take_a_set_number() {
        let system = system();
        let mut settings = Settings::default();
        let every = Target::Every;
        apply(&mut settings, &system, every, "windows", Change::Chosen(1)).unwrap();
        assert_eq!(settings.displays.made, Made::Off);
        assert_eq!(settings.for_device(STUDIO).connect_windows, MAX_STREAMS);
        assert_eq!(
            summary(Section::Displays, &settings, &system),
            "No made displays · A window for each display"
        );

        apply(&mut settings, &system, every, "windows", Change::Chosen(2)).unwrap();
        let rows = rows(Section::Displays, &settings, &system);
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["made", "windows", "window-count"]);
        assert_eq!(row(&rows, "window-count").options, ["2", "3", "4"]);
        assert_eq!(row(&rows, "window-count").chosen, 0);
        assert_eq!(settings.for_device(STUDIO).connect_windows, 2);
        apply(
            &mut settings,
            &system,
            every,
            "window-count",
            Change::Chosen(1),
        )
        .unwrap();
        assert_eq!(settings.for_device(STUDIO).connect_windows, 3);
        assert_eq!(
            summary(Section::Displays, &settings, &system),
            "No made displays · 3 windows"
        );

        // A device can follow the set number while every other opens one window.
        apply(&mut settings, &system, every, "windows", Change::Chosen(0)).unwrap();
        apply(
            &mut settings,
            &system,
            Target::Device(STUDIO),
            "device-windows",
            Change::Chosen(3),
        )
        .unwrap();
        assert_eq!(settings.for_device(STUDIO).connect_windows, 3);
        assert_eq!(settings.for_device(Fingerprint([4; 32])).connect_windows, 1);
        assert_eq!(overrides(&settings, STUDIO), "Own settings: 3 windows");
    }

    #[test]
    fn host_options_validate_and_save() {
        let mut settings = Settings::default();
        let system = System {
            mac_keep_displays: true,
            host_summary: "Listening on 192.0.2.21".into(),
            ..System::default()
        };
        assert_eq!(
            summary(Section::Host, &settings, &system),
            "Listening on 192.0.2.21"
        );
        let mac_rows = host_rows(&settings, true);
        assert_eq!(mac_rows.len(), 3);
        let win_rows = host_rows(&settings, false);
        assert_eq!(win_rows.len(), 2);

        apply(
            &mut settings,
            &system,
            Target::Every,
            "host-port",
            Change::Entered("9000".into()),
        )
        .unwrap();
        assert_eq!(settings.host.port, 9000);
        assert!(
            apply(
                &mut settings,
                &system,
                Target::Every,
                "host-port",
                Change::Entered("0".into()),
            )
            .is_err()
        );
        apply(
            &mut settings,
            &system,
            Target::Every,
            "host-port",
            Change::Entered("".into()),
        )
        .unwrap();
        assert_eq!(settings.host.port, deskstream_proto::DEFAULT_PORT);

        apply(
            &mut settings,
            &system,
            Target::Every,
            "host-bitrate",
            Change::Entered("120".into()),
        )
        .unwrap();
        assert_eq!(settings.host.bitrate_mbps, Some(120));
        apply(
            &mut settings,
            &system,
            Target::Every,
            "host-bitrate",
            Change::Entered("Auto".into()),
        )
        .unwrap();
        assert_eq!(settings.host.bitrate_mbps, None);
        assert!(
            apply(
                &mut settings,
                &system,
                Target::Every,
                "host-bitrate",
                Change::Entered("9999".into()),
            )
            .is_err()
        );

        apply(
            &mut settings,
            &system,
            Target::Every,
            "host-keep-displays",
            Change::Toggled(true),
        )
        .unwrap();
        assert!(settings.host.keep_made_displays);

        assert_eq!(host_rename(&mut settings, "  Mac Pro  "), Outcome::Changed);
        assert_eq!(settings.host.name.as_deref(), Some("Mac Pro"));
        assert_eq!(host_rename(&mut settings, "Mac Pro"), Outcome::Unchanged);
        assert_eq!(host_rename(&mut settings, "   "), Outcome::Changed);
        assert_eq!(settings.host.name, None);
    }
}
