//! What the person chose: for every session and for the launcher, and per paired device what
//! differs from that. One file, read by each session as it starts, by the command line and by
//! the launcher, on any OS.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use deskstream_audio::MARGIN_US;
use deskstream_net::identity::Fingerprint;
use deskstream_net::store;
use deskstream_proto::control::{MAX_FPS, MAX_STREAMS, SessionRequests, VideoFormat};
use deskstream_proto::share;
use serde::{Deserialize, Serialize};

pub const FILE: &str = "settings.json";
/// Where sound and the microphone were kept before this file, read once to carry them over.
const AUDIO_FILE: &str = "audio.json";
/// The launcher's own file, which kept whether sessions start with the stats overlay.
const LAUNCHER_FILE: &str = "launcher.json";
/// The paired devices, which kept whether each shared the clipboard.
pub(crate) const KNOWN_HOSTS_FILE: &str = "known_hosts.json";

/// The bitrate limits a person can type, in megabits per second.
pub const BITRATE_MBPS: std::ops::RangeInclusive<u32> = 2..=500;
/// The bitrate cap limits for this computer's host, in megabits per second.
pub const HOST_BITRATE_MBPS: std::ops::RangeInclusive<u32> = 1..=1000;
/// The longest nickname or host name kept, in characters.
pub const NICKNAME_CHARS: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub general: General,
    pub host: Host,
    pub video: Video,
    pub sound: Sound,
    pub input: Input,
    pub session: Session,
    pub displays: Displays,
    pub overlay: Overlay,
    pub sharing: Sharing,
    pub window: Window,
    /// What differs for each paired device, by its certificate, so pairing it again at another
    /// address keeps it.
    pub devices: BTreeMap<Fingerprint, DeviceSettings>,
}

impl Settings {
    /// Enables hosting automatically once when upgrading a machine that already has paired
    /// clients, without forcing it through first-run setup or overriding a later disable.
    pub fn adopt_existing_host(&mut self, has_paired_clients: bool) -> bool {
        if !self.general.setup_completed && !self.host.enabled && has_paired_clients {
            self.host.enabled = true;
            self.general.setup_completed = true;
            return true;
        }
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub close: Close,
    pub theme: Theme,
    pub on_open: OnOpen,
    /// Open the window when the OS starts DeskStream at sign-in, instead of waiting in the tray or
    /// menu bar.
    pub show_window_at_sign_in: bool,
    /// Set once the first-run setup flow finishes or is skipped on an upgraded install.
    pub setup_completed: bool,
    /// Persisted before macOS restarts DeskStream to apply Screen Recording permission.
    pub resume_mac_permissions: bool,
    /// Ask GitHub for a newer release at start and once a day.
    pub check_for_updates: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            close: Close::default(),
            theme: Theme::default(),
            on_open: OnOpen::default(),
            show_window_at_sign_in: false,
            setup_completed: false,
            resume_mac_permissions: false,
            check_for_updates: true,
        }
    }
}

/// Hosting on this computer: whether it accepts incoming connections and how it advertises and
/// streams itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Host {
    pub enabled: bool,
    /// Name shown to connecting devices. None uses the computer's name.
    pub name: Option<String>,
    /// UDP port to listen on.
    pub port: u16,
    /// Optional video bitrate cap in megabits per second. None chooses automatically.
    pub bitrate_mbps: Option<u32>,
    /// On macOS, keep virtual displays made for sessions after they end.
    pub keep_made_displays: bool,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            enabled: false,
            name: None,
            port: deskstream_proto::DEFAULT_PORT,
            bitrate_mbps: None,
            keep_made_displays: false,
        }
    }
}

/// What closing the launcher's window does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Close {
    #[default]
    Tray,
    Quit,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    /// Light or dark as the OS's apps are.
    #[default]
    System,
    Light,
    Dark,
}

/// What the launcher does when it starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OnOpen {
    #[default]
    ShowDevices,
    /// Connect to the device used last, once it answers.
    ConnectLast,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredVideo")]
pub struct Video {
    pub mode: Mode,
    pub format: Format,
    pub bitrate: Bitrate,
    pub frame_rate: FrameRate,
    /// Wait for display refresh to prevent tearing at the cost of extra delay.
    pub vsync: bool,
}

/// [`Video`] as files keep it, which before the modes had no mode.
#[derive(Default, Deserialize)]
#[serde(default)]
struct StoredVideo {
    mode: Option<Mode>,
    format: Format,
    bitrate: Bitrate,
    frame_rate: FrameRate,
    vsync: bool,
}

impl From<StoredVideo> for Video {
    /// A file from before the modes asked for HEVC 4:2:0 to stream with less delay, which Low
    /// latency now does with more besides.
    fn from(stored: StoredVideo) -> Self {
        let (mode, format) = match (stored.mode, stored.format) {
            (Some(mode), format) => (mode, format),
            (None, Format::Only(Mode::LATENCY_FORMAT)) => (Mode::Latency, Format::Auto),
            (None, format) => (Mode::Quality, format),
        };
        Self {
            mode,
            format,
            bitrate: stored.bitrate,
            frame_rate: match stored.frame_rate {
                FrameRate::Display => FrameRate::Display,
                FrameRate::Limit(fps) => FrameRate::Limit(fps.clamp(1, MAX_FPS)),
            },
            vsync: stored.vsync,
        }
    }
}

/// The most frames a second Auto asks for. More takes a Windows host and in proportion more of the
/// network, so it is opt-in.
const AUTO_MAX_FPS: u32 = 120;

/// How to spend what the host's encoder can do in a frame's time, which follows the pixels it
/// encodes: a Mac's takes about 16 ms for 3840x2160 whatever the format, and 8 to 9 ms for
/// 2560x1440.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    /// The sharpest format both machines can do, up to 3840x2160 worth of pixels.
    /// Defaults to 60 fps to fit the Mac encoder. A higher rate is opt-in.
    #[default]
    Quality,
    /// HEVC 4:2:0, up to 2304x1296 worth of pixels. Defaults to up to 120 fps, at which a Mac
    /// still encodes each frame in time; a higher rate is opt-in. Its frames are smaller and
    /// decode sooner; text is softer.
    Latency,
}

impl Mode {
    const LATENCY_FORMAT: VideoFormat = VideoFormat::HevcMain;

    /// The format Auto stands for, or None for the sharpest both machines can do.
    pub fn format(self) -> Option<VideoFormat> {
        match self {
            Self::Quality => None,
            Self::Latency => Some(Self::LATENCY_FORMAT),
        }
    }

    /// The most pixels a frame may have.
    fn pixels(self) -> u64 {
        match self {
            Self::Quality => 3840 * 2160,
            Self::Latency => 2304 * 1296,
        }
    }

    /// The largest picture to ask for on a monitor of `size` pixels: the monitor itself, or
    /// within the mode's pixels at the monitor's aspect, each side a multiple of 16, which the
    /// Mac's encoder takes about 2 ms a frame faster.
    pub fn size(self, size: (u32, u32)) -> (u32, u32) {
        let (width, height) = (u64::from(size.0.max(1)), u64::from(size.1.max(1)));
        let pixels = width * height;
        if pixels <= self.pixels() {
            return size;
        }
        let scale = (self.pixels() as f64 / pixels as f64).sqrt();
        let side = |side: u64| {
            let side = (side as f64 * scale).floor() as u32;
            (side - side % 16).max(16)
        };
        (side(width), side(height))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Format {
    /// What the mode streams.
    #[default]
    Auto,
    Only(VideoFormat),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Bitrate {
    /// What the host chooses for the format, size and frame rate.
    #[default]
    Auto,
    /// At most this many megabits per second.
    Limit(u32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameRate {
    /// Follow the display within the mode's automatic frame budget.
    #[default]
    Display,
    /// At most this many frames a second, and never faster than the display.
    Limit(u32),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sound {
    /// Play the device's sound.
    pub play: bool,
    pub speaker: AudioDevice,
    /// Send this machine's microphone. Off until turned on, since it sends what the room says.
    pub microphone: bool,
    pub microphone_device: AudioDevice,
    pub delay: SoundDelay,
}

impl Default for Sound {
    fn default() -> Self {
        Self {
            play: true,
            speaker: AudioDevice::Default,
            microphone: false,
            microphone_device: AudioDevice::Default,
            delay: SoundDelay::Lowest,
        }
    }
}

/// The sound devices the OS has in one direction, by its id for each and its name.
pub type DeviceList = Vec<(String, String)>;

/// Which of the OS's sound devices to use.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioDevice {
    /// Whichever the OS uses by default, following it when it switches.
    #[default]
    Default,
    /// One device, by the OS's id for it, and its name for when it is not there.
    Chosen { id: String, name: String },
}

/// How much sound the playout keeps queued against a network's jitter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SoundDelay {
    #[default]
    Lowest,
    /// 20 ms more, for Wi-Fi or a busy network.
    Steadier,
}

impl SoundDelay {
    /// What the playout keeps at the queue's lowest point.
    pub fn margin_us(self) -> i64 {
        match self {
            Self::Lowest => MARGIN_US,
            Self::Steadier => MARGIN_US + 20_000,
        }
    }
}

/// How this machine's keyboard reaches the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Input {
    /// Swap Command and Control between a Mac and a PC, so the key under the thumb copies and
    /// pastes on both.
    pub swap_command_control: bool,
}

impl Default for Input {
    /// The file is this machine's, so the default is what its client always did: a Mac's keeps
    /// Command for copy and paste on a PC, a PC's sends each key as it sits.
    fn default() -> Self {
        Self {
            swap_command_control: cfg!(target_os = "macos"),
        }
    }
}

/// What the device does around a session, at this machine's request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub lock_when_ended: bool,
    /// End a session after this many minutes without input.
    pub idle_timeout_minutes: Option<u32>,
}

/// Displays a device that can make them makes for a session, and the windows a session opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Displays {
    pub made: Made,
    /// How many windows a session opens at connect.
    pub windows: ConnectWindows,
    /// How many, the session's own included, with [`ConnectWindows::Count`]. Kept while
    /// another choice is made, as `count` is.
    pub window_count: u32,
    /// How many to make, and their shape, with [`Made::Count`]. Kept while another choice is
    /// made, so choosing it again brings them back.
    pub count: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

impl Default for Displays {
    fn default() -> Self {
        Self {
            made: Made::Off,
            windows: ConnectWindows::One,
            window_count: 2,
            count: 2,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        }
    }
}

/// Which displays to make as a session starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Made {
    #[default]
    Off,
    PerMonitor,
    Count,
}

/// The windows a session opens at connect, on a client that opens several: each shows one of
/// the device's displays, those made at connect first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectWindows {
    /// The session's window alone.
    #[default]
    One,
    /// A window for each display, as many as a session streams.
    Each,
    /// The number in [`Displays::window_count`].
    Count,
}

/// The displays to make as a session starts. Each is a desktop of its own on the device, which
/// stays until the session ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MadeDisplays {
    /// None: the session shows the device's own displays.
    #[default]
    Off,
    /// One for each of this PC's monitors, at its size and refresh rate.
    PerMonitor,
    /// `count` displays, each `width` by `height` at `refresh_hz`.
    Count {
        count: u32,
        width: u32,
        height: u32,
        refresh_hz: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Overlay {
    /// Start each session with the stats overlay showing.
    pub at_start: bool,
    pub corner: Corner,
    pub detail: Detail,
    /// Name network and performance trouble over the picture, even with the stats hidden.
    pub warnings: bool,
}

impl Default for Overlay {
    fn default() -> Self {
        Self {
            at_start: false,
            corner: Corner::TopLeft,
            detail: Detail::Full,
            warnings: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Corner {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Detail {
    /// One line: frame rate, latency and round trip.
    Compact,
    #[default]
    Full,
}

/// The session window.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Window {
    /// Show the session menu's button over the picture.
    pub menu_button: bool,
    /// Where the button's centre sits, as a fraction of the window's width and height; None
    /// for the top centre. A session writes it when the button is dragged.
    pub menu_button_at: Option<(f32, f32)>,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            menu_button: true,
            menu_button_at: None,
        }
    }
}

/// What sessions share with the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sharing {
    pub clipboard: bool,
}

impl Default for Sharing {
    fn default() -> Self {
        Self { clipboard: true }
    }
}

/// What differs for one device. Each None follows the settings for every device.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceSettings {
    pub nickname: Option<String>,
    pub mode: Option<Mode>,
    pub format: Option<Format>,
    pub bitrate: Option<Bitrate>,
    pub sound: Option<bool>,
    pub swap_command_control: Option<bool>,
    pub made: Option<Made>,
    pub windows: Option<ConnectWindows>,
}

impl DeviceSettings {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Everything a session with one device follows, its overrides applied.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionSettings {
    pub mode: Mode,
    pub format: Format,
    pub bitrate: Bitrate,
    pub frame_rate: FrameRate,
    pub vsync: bool,
    pub sound: Sound,
    pub swap_command_control: bool,
    pub overlay: Overlay,
    pub window: Window,
    pub sharing: share::Sharing,
    pub requests: SessionRequests,
    pub made_displays: MadeDisplays,
    /// How many windows to open at connect, the session's own included: from 1 to
    /// [`MAX_STREAMS`], fewer when there are fewer displays to show.
    pub connect_windows: usize,
}

impl SessionSettings {
    /// The most bits per second to ask for, or None for the host's choice.
    pub fn max_bitrate(&self) -> Option<u32> {
        match self.bitrate {
            Bitrate::Auto => None,
            Bitrate::Limit(mbps) => Some(mbps.saturating_mul(1_000_000)),
        }
    }

    /// The one format to ask for in `mode`, or None to offer every one this machine shows.
    pub fn format(&self, mode: Mode) -> Option<VideoFormat> {
        match self.format {
            Format::Auto => mode.format(),
            Format::Only(format) => Some(format),
        }
    }

    /// The fastest frame rate to ask for in `mode` on a display refreshing at `refresh`.
    pub fn max_fps(&self, mode: Mode, refresh: u32) -> u32 {
        let limit = match (mode, self.frame_rate) {
            (Mode::Quality, FrameRate::Display) => 60,
            (Mode::Latency, FrameRate::Display) => AUTO_MAX_FPS,
            (_, FrameRate::Limit(fps)) => fps,
        };
        limit.min(refresh).clamp(1, MAX_FPS)
    }
}

impl Settings {
    /// What a session with the device of `fingerprint` follows.
    pub fn for_device(&self, fingerprint: Fingerprint) -> SessionSettings {
        let device = self.devices.get(&fingerprint).cloned().unwrap_or_default();
        let mut sound = self.sound.clone();
        if let Some(play) = device.sound {
            sound.play = play;
        }
        SessionSettings {
            mode: device.mode.unwrap_or(self.video.mode),
            format: device.format.unwrap_or(self.video.format),
            bitrate: device.bitrate.unwrap_or(self.video.bitrate),
            frame_rate: self.video.frame_rate,
            vsync: self.video.vsync,
            sound,
            swap_command_control: device
                .swap_command_control
                .unwrap_or(self.input.swap_command_control),
            overlay: self.overlay,
            window: self.window,
            sharing: share::Sharing {
                clipboard: self.sharing.clipboard,
            },
            requests: SessionRequests {
                lock_when_ended: self.session.lock_when_ended,
                idle_timeout_secs: self
                    .session
                    .idle_timeout_minutes
                    .map(|minutes| minutes.saturating_mul(60)),
            },
            made_displays: match device.made.unwrap_or(self.displays.made) {
                Made::Off => MadeDisplays::Off,
                Made::PerMonitor => MadeDisplays::PerMonitor,
                Made::Count => MadeDisplays::Count {
                    count: self.displays.count,
                    width: self.displays.width,
                    height: self.displays.height,
                    refresh_hz: self.displays.refresh_hz,
                },
            },
            connect_windows: match device.windows.unwrap_or(self.displays.windows) {
                ConnectWindows::One => 1,
                ConnectWindows::Each => MAX_STREAMS,
                // A hand-edited file can hold any number.
                ConnectWindows::Count => {
                    (self.displays.window_count as usize).clamp(1, MAX_STREAMS)
                }
            },
        }
    }

    pub fn device(&self, fingerprint: Fingerprint) -> DeviceSettings {
        self.devices.get(&fingerprint).cloned().unwrap_or_default()
    }

    /// Replaces what differs for a device, keeping no entry for one that follows every setting.
    pub fn set_device(&mut self, fingerprint: Fingerprint, mut device: DeviceSettings) {
        device.nickname = device.nickname.and_then(|name| clean_nickname(&name));
        if device.is_empty() {
            self.devices.remove(&fingerprint);
        } else {
            self.devices.insert(fingerprint, device);
        }
    }

    /// The name to show for a device: its nickname, or the name it gives.
    pub fn display_name<'a>(&'a self, fingerprint: Fingerprint, name: &'a str) -> &'a str {
        self.devices
            .get(&fingerprint)
            .and_then(|device| device.nickname.as_deref())
            .unwrap_or(name)
    }
}

/// A nickname as kept: trimmed and at most [`NICKNAME_CHARS`], or None when nothing is left.
pub fn clean_nickname(text: &str) -> Option<String> {
    let name: String = text.trim().chars().take(NICKNAME_CHARS).collect();
    let name = name.trim_end().to_owned();
    (!name.is_empty()).then_some(name)
}

/// A typed bitrate limit, or None when it is not a number in [`BITRATE_MBPS`].
pub fn parse_bitrate(text: &str) -> Option<u32> {
    text.trim()
        .parse()
        .ok()
        .filter(|mbps| BITRATE_MBPS.contains(mbps))
}

/// A typed host bitrate cap, or None when it is not a number in [`HOST_BITRATE_MBPS`].
pub fn parse_host_bitrate(text: &str) -> Option<u32> {
    text.trim()
        .parse()
        .ok()
        .filter(|mbps| HOST_BITRATE_MBPS.contains(mbps))
}

/// A typed UDP port, or None when it is not in `1..=65535`.
pub fn parse_port(text: &str) -> Option<u16> {
    text.trim().parse().ok().filter(|&port| port > 0)
}

/// Reads the settings in `dir`, made by [`create`] the first time.
pub fn load(dir: &Path) -> Result<Settings> {
    match create(dir)? {
        Some(settings) => Ok(settings),
        None => Ok(store::load(&dir.join(FILE))?),
    }
}

/// Makes the settings file when there is none yet: carries over what was kept before it, writes
/// it, then deletes the old file it replaced. Returns what it wrote, or None when it was there.
pub fn create(dir: &Path) -> Result<Option<Settings>> {
    let path = dir.join(FILE);
    let exists = path
        .try_exists()
        .with_context(|| format!("could not check for {}", path.display()))?;
    if exists {
        return Ok(None);
    }
    let settings = migrated(dir)?;
    store::save(&path, &settings)?;
    let audio = dir.join(AUDIO_FILE);
    match std::fs::remove_file(&audio) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        // Harmless left behind: the settings file now wins.
        Err(error) => tracing::warn!("could not remove {}: {error}", audio.display()),
    }
    Ok(Some(settings))
}

pub fn save(dir: &Path, settings: &Settings) -> Result<()> {
    Ok(store::save(&dir.join(FILE), settings)?)
}

/// The settings from the files before this one, or the defaults where there were none.
fn migrated(dir: &Path) -> Result<Settings> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct OldAudio {
        sound: Option<bool>,
        microphone: Option<bool>,
    }
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct OldLauncher {
        show_stats: bool,
    }
    #[derive(Deserialize)]
    struct OldHost {
        share_clipboard: Option<bool>,
    }
    let audio: OldAudio = store::load(&dir.join(AUDIO_FILE))
        .with_context(|| format!("could not carry over {AUDIO_FILE}"))?;
    let launcher: OldLauncher = store::load(&dir.join(LAUNCHER_FILE))
        .with_context(|| format!("could not carry over the stats setting in {LAUNCHER_FILE}"))?;
    let hosts: Vec<OldHost> = store::load(&dir.join(KNOWN_HOSTS_FILE)).with_context(|| {
        format!("could not carry over clipboard sharing from {KNOWN_HOSTS_FILE}")
    })?;
    let mut settings = Settings::default();
    settings.sound.play = audio.sound.unwrap_or(settings.sound.play);
    settings.sound.microphone = audio.microphone.unwrap_or(settings.sound.microphone);
    settings.overlay.at_start = launcher.show_stats;
    // Shared only if every paired device had it on, so no device the person turned off starts
    // sharing; a device paired before sharing existed had it on.
    settings.sharing.clipboard = hosts
        .iter()
        .all(|host| host.share_clipboard.unwrap_or(true));
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STUDIO: Fingerprint = Fingerprint([3; 32]);

    #[test]
    fn a_first_load_carries_over_the_old_files_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(AUDIO_FILE),
            r#"{"sound":false,"microphone":true}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join(LAUNCHER_FILE),
            r#"{ "show_stats": true, "last_used": { "studio.local": 1765000000 } }"#,
        )
        .unwrap();
        let settings = load(dir.path()).unwrap();
        assert!(!settings.sound.play);
        assert!(settings.sound.microphone);
        assert!(settings.overlay.at_start);
        assert!(
            !dir.path().join(AUDIO_FILE).exists(),
            "the old file is gone"
        );
        assert!(
            dir.path().join(LAUNCHER_FILE).exists(),
            "the launcher keeps its own file"
        );
        // Changed after the migration, the setting is not carried over again.
        let mut changed = settings;
        changed.overlay.at_start = false;
        save(dir.path(), &changed).unwrap();
        assert_eq!(load(dir.path()).unwrap(), changed);
    }

    #[test]
    fn with_nothing_to_carry_over_the_defaults_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let settings = load(dir.path()).unwrap();
        assert_eq!(settings, Settings::default());
        assert!(settings.sound.play && !settings.sound.microphone);
        assert!(dir.path().join(FILE).exists());
        // A file from before the microphone keeps its sound and leaves the microphone off.
        let older = tempfile::tempdir().unwrap();
        std::fs::write(older.path().join(AUDIO_FILE), r#"{"sound":false}"#).unwrap();
        let settings = load(older.path()).unwrap();
        assert!(!settings.sound.play && !settings.sound.microphone);
    }

    #[test]
    fn the_clipboard_is_shared_only_if_every_device_had_it_on() {
        let carried = |hosts: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(KNOWN_HOSTS_FILE), hosts).unwrap();
            load(dir.path()).unwrap().sharing.clipboard
        };
        let host = |share: &str| {
            format!(r#"{{ "name": "Mac", "address": "mac.local", "fingerprint": "00"{share} }}"#)
        };
        let off = host(r#", "share_clipboard": false"#);
        let on = host(r#", "share_clipboard": true"#);
        assert!(!carried(&format!("[{off}, {on}]")));
        assert!(carried(&format!("[{on}, {on}]")));
        assert!(
            carried(&format!("[{on}, {}]", host(""))),
            "a device paired before sharing existed had it on"
        );
        assert!(carried("[]"));
    }

    #[test]
    fn a_damaged_file_is_an_error_not_silent_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), "{ not json").unwrap();
        let error = load(dir.path()).unwrap_err();
        assert!(format!("{error:#}").contains(FILE), "{error:#}");
        let old = tempfile::tempdir().unwrap();
        std::fs::write(old.path().join(AUDIO_FILE), "{ not json").unwrap();
        assert!(load(old.path()).is_err());
        assert!(
            !old.path().join(FILE).exists(),
            "nothing is written over a file that could not be carried over"
        );
    }

    #[test]
    fn a_file_with_only_some_settings_fills_in_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(FILE),
            r#"{ "video": { "vsync": true }, "devices": {} }"#,
        )
        .unwrap();
        let settings = load(dir.path()).unwrap();
        assert!(settings.video.vsync);
        assert_eq!(settings.video.format, Format::Auto);
        assert!(settings.overlay.warnings);
    }

    #[test]
    fn windows_at_connect_open_the_set_number_within_what_a_session_streams() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(FILE),
            r#"{ "displays": { "made": "PerMonitor", "windows": "Each" } }"#,
        )
        .unwrap();
        let mut settings = load(dir.path()).unwrap();
        assert_eq!(settings.displays.windows, ConnectWindows::Each);
        assert_eq!(settings.displays.window_count, 2);
        assert_eq!(settings.for_device(STUDIO).connect_windows, MAX_STREAMS);
        settings.displays.windows = ConnectWindows::Count;
        settings.displays.window_count = 3;
        assert_eq!(settings.for_device(STUDIO).connect_windows, 3);
        settings.displays.window_count = 9;
        assert_eq!(
            settings.for_device(STUDIO).connect_windows,
            MAX_STREAMS,
            "a hand-edited number past what a session streams"
        );
        settings.displays.window_count = 0;
        assert_eq!(settings.for_device(STUDIO).connect_windows, 1);
    }

    #[test]
    fn a_device_follows_every_setting_but_what_it_overrides() {
        let mut settings = Settings::default();
        settings.video.bitrate = Bitrate::Limit(80);
        settings.session.idle_timeout_minutes = Some(30);
        settings.displays.made = Made::PerMonitor;
        settings.set_device(
            STUDIO,
            DeviceSettings {
                nickname: Some("  Studio  ".into()),
                mode: Some(Mode::Latency),
                format: Some(Format::Only(VideoFormat::H264)),
                bitrate: Some(Bitrate::Limit(40)),
                sound: Some(false),
                swap_command_control: Some(!settings.input.swap_command_control),
                made: Some(Made::Count),
                windows: Some(ConnectWindows::Each),
            },
        );
        let studio = settings.for_device(STUDIO);
        assert_eq!(studio.connect_windows, MAX_STREAMS);
        assert_eq!(studio.mode, Mode::Latency);
        assert_eq!(studio.format, Format::Only(VideoFormat::H264));
        assert_eq!(studio.max_bitrate(), Some(40_000_000));
        assert!(!studio.sound.play);
        assert_ne!(
            studio.swap_command_control,
            settings.input.swap_command_control
        );
        assert_eq!(studio.requests.idle_timeout_secs, Some(1_800));
        assert_eq!(
            studio.made_displays,
            MadeDisplays::Count {
                count: 2,
                width: 1920,
                height: 1080,
                refresh_hz: 60
            },
            "its own choice, with the count and shape every device has"
        );
        assert_eq!(settings.display_name(STUDIO, "Mac Studio"), "Studio");

        let other = settings.for_device(Fingerprint([4; 32]));
        assert_eq!(other.mode, Mode::Quality);
        assert_eq!(other.format, Format::Auto);
        assert_eq!(other.max_bitrate(), Some(80_000_000));
        assert!(other.sound.play);
        assert_eq!(
            other.swap_command_control,
            settings.input.swap_command_control
        );
        assert_eq!(other.made_displays, MadeDisplays::PerMonitor);
        assert_eq!(other.connect_windows, 1);
        assert_eq!(settings.display_name(Fingerprint([4; 32]), "iMac"), "iMac");
    }

    #[test]
    fn a_device_that_follows_everything_keeps_no_entry() {
        let mut settings = Settings::default();
        settings.set_device(
            STUDIO,
            DeviceSettings {
                nickname: Some("   ".into()),
                ..DeviceSettings::default()
            },
        );
        assert!(settings.devices.is_empty());
    }

    #[test]
    fn device_overrides_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = load(dir.path()).unwrap();
        settings.set_device(
            STUDIO,
            DeviceSettings {
                bitrate: Some(Bitrate::Auto),
                ..DeviceSettings::default()
            },
        );
        settings.sound.speaker = AudioDevice::Chosen {
            id: "{0.0.0.00000000}.{abc}".into(),
            name: "Headphones".into(),
        };
        save(dir.path(), &settings).unwrap();
        assert_eq!(load(dir.path()).unwrap(), settings);
    }

    #[test]
    fn a_file_from_before_the_modes_turns_hevc_into_low_latency_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(FILE),
            r#"{ "video": { "format": { "Only": "HevcMain" }, "bitrate": { "Limit": 40 } } }"#,
        )
        .unwrap();
        let settings = load(dir.path()).unwrap();
        assert_eq!(settings.video.mode, Mode::Latency);
        assert_eq!(settings.video.format, Format::Auto);
        assert_eq!(settings.video.bitrate, Bitrate::Limit(40));
        // Chosen again after the move, the format stays an override of Quality.
        let mut chosen = settings;
        chosen.video.mode = Mode::Quality;
        chosen.video.format = Format::Only(VideoFormat::HevcMain);
        save(dir.path(), &chosen).unwrap();
        assert_eq!(load(dir.path()).unwrap(), chosen);

        let other = tempfile::tempdir().unwrap();
        std::fs::write(
            other.path().join(FILE),
            r#"{ "video": { "format": { "Only": "H264" } } }"#,
        )
        .unwrap();
        let settings = load(other.path()).unwrap();
        assert_eq!(settings.video.mode, Mode::Quality);
        assert_eq!(settings.video.format, Format::Only(VideoFormat::H264));
    }

    #[test]
    fn modes_spend_their_pixels_at_the_monitors_aspect() {
        assert_eq!(Mode::Quality.size((3840, 2160)), (3840, 2160));
        assert_eq!(Mode::Quality.size((5120, 2880)), (3840, 2160));
        assert_eq!(Mode::Quality.size((3440, 1440)), (3440, 1440));
        assert_eq!(Mode::Latency.size((3840, 2160)), (2304, 1296));
        assert_eq!(Mode::Latency.size((2560, 1440)), (2304, 1296));
        assert_eq!(Mode::Latency.size((3440, 1440)), (2656, 1104));
        assert_eq!(Mode::Latency.size((2560, 1600)), (2176, 1360));
        assert_eq!(Mode::Latency.size((1920, 1080)), (1920, 1080));
    }

    #[test]
    fn frame_rates_and_bitrates_are_bounded() {
        let mut settings = Settings::default().for_device(STUDIO);
        assert_eq!(settings.max_fps(Mode::Latency, 144), 120);
        assert_eq!(settings.max_fps(Mode::Quality, 144), 60);
        assert_eq!(settings.max_fps(Mode::Quality, 50), 50);
        settings.frame_rate = FrameRate::Limit(240);
        assert_eq!(
            settings.max_fps(Mode::Latency, 90),
            90,
            "never past the display"
        );
        assert_eq!(settings.max_fps(Mode::Quality, 144), 144);
        assert_eq!(settings.max_fps(Mode::Quality, 540), 240);
        settings.frame_rate = FrameRate::Limit(30);
        assert_eq!(settings.max_fps(Mode::Latency, 144), 30);
        assert_eq!(parse_bitrate(" 40 "), Some(40));
        assert_eq!(parse_bitrate("1"), None);
        assert_eq!(parse_bitrate("forty"), None);
        assert_eq!(
            clean_nickname(&"x".repeat(100)).unwrap().len(),
            NICKNAME_CHARS
        );
        assert_eq!(parse_host_bitrate(" 150 "), Some(150));
        assert_eq!(parse_host_bitrate("0"), None);
        assert_eq!(parse_host_bitrate("1001"), None);
        assert_eq!(parse_port("7420"), Some(7420));
        assert_eq!(parse_port("0"), None);
        assert_eq!(parse_port("70000"), None);
    }

    #[test]
    fn host_settings_round_trip_and_adopt_existing_pairings_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        assert!(!settings.host.enabled);
        assert_eq!(settings.host.port, deskstream_proto::DEFAULT_PORT);
        assert!(!settings.adopt_existing_host(false));
        assert!(!settings.host.enabled);
        assert!(settings.adopt_existing_host(true));
        assert!(settings.host.enabled);
        assert!(settings.general.setup_completed);

        // Turning hosting off afterward does not get overridden on future starts.
        settings.host.enabled = false;
        assert!(!settings.adopt_existing_host(true));
        assert!(!settings.host.enabled);

        settings.host = Host {
            enabled: true,
            name: Some("Studio Mac".into()),
            port: 9000,
            bitrate_mbps: Some(80),
            keep_made_displays: true,
        };
        save(dir.path(), &settings).unwrap();
        assert_eq!(load(dir.path()).unwrap(), settings);
    }
}
