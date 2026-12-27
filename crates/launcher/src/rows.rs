//! What the launcher knows about each paired device, and how its card says it.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use deskstream_net::NetError;
use deskstream_net::store::KnownHost;
use deskstream_proto::control::{Machine, PairRefusal, Presence, Streaming};
use deskstream_proto::{CloseCode, PROTOCOL_VERSION};

use crate::state::{Format, Notes};
use crate::ui::{Glyph, HostRow, Tone};

/// Round trips the card's graph shows, one a second.
const HISTORY: usize = 8;
/// The graph's box, in the path's own units.
const GRAPH_WIDTH: f32 = 56.0;
const GRAPH_HEIGHT: f32 = 20.0;
/// The least round trip the graph's height stands for, so a steady link draws flat instead of
/// magnifying a few microseconds of jitter.
const GRAPH_FLOOR: Duration = Duration::from_millis(2);
/// Round trips below this read as healthy: a LAN, or a VPN close by.
const HEALTHY: Duration = Duration::from_millis(15);
/// Round trips from here on make typing and the pointer feel late.
const SLOW: Duration = Duration::from_millis(50);

/// What a presence watch saw.
#[derive(Debug)]
pub enum Observation {
    Presence(Presence),
    RoundTrip(Duration),
    /// The device answered at another address than its own, which is its own from now on.
    Moved(String),
    /// The device has had time to answer, and the check goes on. Only news to a card whose first
    /// check is still open.
    Unanswered,
    /// The watch could not start, or it ended.
    Failed(NetError),
}

#[derive(Clone, Debug, PartialEq)]
enum Reach {
    Checking,
    /// The first check has waited long enough to say so, and may still be answered.
    Unanswered,
    Answering {
        streaming: Streaming,
    },
    /// Not answering. `seen` is when it last did, if it has since the launcher started.
    Away {
        seen: Option<SystemTime>,
    },
    NotPaired,
    /// The device's protocol version, None when it is too old to say.
    Outdated {
        host: Option<u32>,
    },
    /// A lower-case reason.
    Failed(String),
}

/// What a card's primary button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Start a session, taking over from another PC if need be.
    Connect,
    /// The device forgot this PC: pair with it again.
    PairAgain,
    /// Look for a device that does not answer at once, rather than at the next attempt.
    CheckAgain,
    /// End the session this launcher started, as the session's own Disconnect shortcut does.
    Disconnect,
}

/// One paired device in the launcher.
#[derive(Debug)]
pub struct HostEntry {
    pub known: KnownHost,
    /// The name the device gives now, which may have changed since pairing.
    name: Option<String>,
    /// The name given to it in its settings, shown instead.
    pub nickname: Option<String>,
    /// Its settings that differ from every device's, as its card says them.
    pub overrides: String,
    reach: Reach,
    round_trips: VecDeque<Duration>,
    last_seen: Option<SystemTime>,
    pub last_used: Option<SystemTime>,
    /// What kind of machine it said it is, or last said in an earlier run.
    pub machine: Option<Machine>,
    /// How its last session from this PC streamed.
    pub last_stream: Option<Format>,
    /// Highest protocol version the device reported in its last presence answer.
    host_protocol: Option<u32>,
    /// This launcher is running a session with the device.
    pub session_here: bool,
}

impl HostEntry {
    /// A device as the launcher last knew it: when it was used and what it said of itself.
    pub fn new(known: KnownHost, last_used: Option<SystemTime>, notes: Notes) -> Self {
        Self {
            known,
            name: None,
            nickname: None,
            overrides: String::new(),
            reach: Reach::Checking,
            round_trips: VecDeque::with_capacity(HISTORY),
            last_seen: None,
            last_used,
            machine: notes.machine,
            last_stream: notes.stream,
            host_protocol: None,
            session_here: false,
        }
    }

    /// The name to show: its nickname, or the name it gives.
    pub fn name(&self) -> &str {
        self.nickname
            .as_deref()
            .unwrap_or_else(|| self.given_name())
    }

    /// The name the device gives itself.
    pub fn given_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.known.name)
    }

    pub fn observe(&mut self, observation: Observation, now: SystemTime) {
        match observation {
            Observation::Presence(presence) => {
                self.name = Some(presence.host_name);
                self.machine = presence.machine;
                self.host_protocol = Some(presence.protocol);
                self.reach = Reach::Answering {
                    streaming: presence.streaming,
                };
                self.last_seen = Some(now);
            }
            Observation::RoundTrip(round_trip) => {
                if matches!(self.reach, Reach::Answering { .. }) {
                    if self.round_trips.len() == HISTORY {
                        self.round_trips.pop_front();
                    }
                    self.round_trips.push_back(round_trip);
                    self.last_seen = Some(now);
                }
            }
            Observation::Moved(address) => self.known.address = address,
            Observation::Unanswered => {
                if self.reach == Reach::Checking {
                    self.reach = Reach::Unanswered;
                }
            }
            Observation::Failed(error) => {
                self.round_trips.clear();
                self.host_protocol = None;
                self.reach = match error {
                    NetError::Closed(CloseCode::NotPaired) => Reach::NotPaired,
                    NetError::VersionMismatch { host } => Reach::Outdated { host },
                    NetError::Closed(CloseCode::VersionMismatch) => Reach::Outdated { host: None },
                    // A device that sleeps, quits DeskStream or leaves the network all look alike
                    // from here, and so does a name that only resolves while it is awake.
                    error if error.is_unanswered() => Reach::Away {
                        seen: self.last_seen,
                    },
                    NetError::Closed(_) | NetError::Resolve { .. } => Reach::Away {
                        seen: self.last_seen,
                    },
                    error => Reach::Failed(error.to_string()),
                };
            }
        }
    }

    /// The device is being looked for afresh, so what was known of its answering no longer counts.
    pub fn check_again(&mut self) {
        self.reach = Reach::Checking;
    }

    /// Whether the device answers right now.
    pub fn is_online(&self) -> bool {
        matches!(self.reach, Reach::Answering { .. })
    }

    /// Whether the device is streaming to this PC, as far as either side knows.
    fn streaming_here(&self) -> bool {
        self.session_here
            || matches!(
                self.reach,
                Reach::Answering {
                    streaming: Streaming::You
                }
            )
    }

    /// What the card's primary button can do now, if anything. A device still being checked takes a
    /// connection at once rather than after its first answer: the session's own handshake finds
    /// out as soon as the watch's would.
    pub fn action(&self) -> Option<Action> {
        match &self.reach {
            _ if self.session_here => Some(Action::Disconnect),
            // Started from a terminal, so this launcher cannot end it.
            _ if self.streaming_here() => None,
            Reach::Checking | Reach::Unanswered | Reach::Answering { .. } => Some(Action::Connect),
            Reach::NotPaired => Some(Action::PairAgain),
            Reach::Away { .. } | Reach::Outdated { .. } | Reach::Failed(_) => {
                Some(Action::CheckAgain)
            }
        }
    }

    /// The tray menu's entry for this device.
    pub fn tray_title(&self) -> String {
        match &self.reach {
            _ if self.session_here => format!("Disconnect from {}", self.name()),
            _ if self.streaming_here() => format!("{} (connected)", self.name()),
            Reach::Answering {
                streaming: Streaming::Other(_),
            } => format!("Take over {}", self.name()),
            _ if self.action() == Some(Action::Connect) => format!("Connect to {}", self.name()),
            _ => format!("{} (offline)", self.name()),
        }
    }

    pub fn row(&self, now: SystemTime) -> HostRow {
        let address = self.known.address.as_str();
        let (action, action_glyph) = match self.action() {
            Some(Action::PairAgain) => ("Pair again", Glyph::Link),
            Some(Action::Disconnect) => ("Disconnect", Glyph::Power),
            Some(Action::CheckAgain) => ("Check again", Glyph::Refresh),
            Some(Action::Connect) => ("Connect", Glyph::Play),
            // Streaming here already, from a terminal.
            None => ("", Glyph::None),
        };
        let mut row = HostRow {
            name: self.name().into(),
            address: address.into(),
            machine: match self.machine {
                Some(Machine::Laptop) => Glyph::Laptop,
                Some(Machine::AllInOne) => Glyph::AllInOne,
                Some(Machine::Compact) => Glyph::Compact,
                Some(Machine::Tower) => Glyph::Tower,
                None => Glyph::Monitor,
            },
            detail: address.into(),
            footnote: match self.last_used {
                Some(used) => format!("Last used {}", ago(now, used)),
                None => "Not used yet".to_owned(),
            },
            format: self.last_stream.map(describe).unwrap_or_default(),
            action: action.into(),
            action_glyph,
            // Only what leads to a session is what the card is for; the rest asks less attention.
            action_primary: matches!(self.action(), Some(Action::Connect | Action::PairAgain)),
            can_act: self.action().is_some(),
            overrides: self.overrides.as_str().into(),
            ..HostRow::default()
        };
        let (status, glyph, tone) = match &self.reach {
            Reach::Answering {
                streaming: Streaming::You,
            } => {
                row.detail = "Streaming on this PC".into();
                ("Streaming", Glyph::Cast, Tone::Warn)
            }
            // Until the device reports the session it is still starting.
            _ if self.session_here => ("Connecting", Glyph::Loader, Tone::Neutral),
            Reach::Checking => ("Checking", Glyph::Loader, Tone::Neutral),
            Reach::Answering {
                streaming: Streaming::Nobody,
            } => {
                if let Some(protocol) = self.host_protocol
                    && protocol != PROTOCOL_VERSION
                {
                    let hint = if protocol > PROTOCOL_VERSION {
                        format!("Update available on {}", deskstream_client::this_computer())
                    } else {
                        "Update available on the device".to_owned()
                    };
                    row.detail = format!("{address} · {hint}");
                }
                if let Some(latest) = self.round_trips.back() {
                    row.reading = (latest.as_secs_f64() * 1e3) as f32;
                    row.history = graph(&self.round_trips);
                    ("", Glyph::None, health(*latest))
                } else {
                    ("Online", Glyph::Wifi, Tone::Ok)
                }
            }
            Reach::Answering {
                streaming: Streaming::Other(client),
            } => {
                row.detail = format!("Streaming to {client}");
                row.action = "Take over".into();
                row.action_glyph = Glyph::Swap;
                ("In use", Glyph::Cast, Tone::Warn)
            }
            Reach::Unanswered => {
                row.detail = "Not answering yet".into();
                ("Offline", Glyph::WifiOff, Tone::Neutral)
            }
            Reach::Away { seen } => {
                row.detail = match seen {
                    Some(seen) => format!("Last seen {}", ago(now, *seen)),
                    None => "Not answering".to_owned(),
                };
                ("Offline", Glyph::WifiOff, Tone::Neutral)
            }
            Reach::NotPaired => {
                row.detail = "This device forgot this PC. Pair it again.".into();
                ("Not paired", Glyph::LinkBroken, Tone::Error)
            }
            Reach::Outdated { host } => {
                row.detail = match host {
                    Some(host) if *host > PROTOCOL_VERSION => "Update DeskStream on this PC",
                    _ => "Update DeskStream on the device",
                }
                .into();
                ("Update", Glyph::ArrowUp, Tone::Warn)
            }
            Reach::Failed(reason) => {
                row.detail = capitalized(reason);
                ("Problem", Glyph::Alert, Tone::Error)
            }
        };
        row.status = status.to_uppercase();
        row.glyph = glyph;
        row.tone = tone;
        row
    }
}

/// How a round trip feels: fine for anything, workable, or too slow to type on comfortably.
fn health(round_trip: Duration) -> Tone {
    if round_trip < HEALTHY {
        Tone::Ok
    } else if round_trip < SLOW {
        Tone::Warn
    } else {
        Tone::Error
    }
}

/// A session's stream as the selected card shows it, such as "HEVC 4:4:4 10-bit · 2560×1440 ·
/// 60 Hz".
fn describe(format: Format) -> String {
    format!(
        "{} · {}×{} · {} Hz",
        format.video.name(),
        format.width,
        format.height,
        format.fps
    )
}

/// Path commands drawing the round trips left to right, the highest at the top.
fn graph(round_trips: &VecDeque<Duration>) -> String {
    if round_trips.len() < 2 {
        return String::new();
    }
    let values: Vec<f32> = round_trips.iter().map(Duration::as_secs_f32).collect();
    let high = values
        .iter()
        .copied()
        .fold(GRAPH_FLOOR.as_secs_f32(), f32::max);
    let step = GRAPH_WIDTH / (HISTORY - 1) as f32;
    // Right-aligned, so the newest sits under the reading as the graph fills.
    let start = (HISTORY - values.len()) as f32 * step;
    let mut path = String::new();
    for (index, value) in values.iter().enumerate() {
        // From zero, with a two-unit margin that keeps the stroke inside the box.
        let y = GRAPH_HEIGHT - 2.0 - value / high * (GRAPH_HEIGHT - 4.0);
        let command = if index == 0 { 'M' } else { 'L' };
        path.push_str(&format!(
            "{command}{:.1} {y:.1} ",
            start + index as f32 * step
        ));
    }
    path.trim_end().to_owned()
}

/// How long ago `then` was, for "Last seen" and "Last used".
pub fn ago(now: SystemTime, then: SystemTime) -> String {
    let seconds = now.duration_since(then).unwrap_or_default().as_secs();
    match seconds {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86_400 => format!("{} h ago", seconds / 3600),
        86_400..172_800 => "yesterday".to_owned(),
        _ => format!("{} days ago", seconds / 86_400),
    }
}

/// Why pairing with `address` failed, and what to do about it.
pub fn pairing_failure(address: &str, error: &NetError) -> String {
    match error {
        NetError::PairingRefused(PairRefusal::WrongPin) => {
            "The PIN is wrong. Check the six digits the device shows and try again.".to_owned()
        }
        NetError::PairingRefused(PairRefusal::NotPairing) => {
            "Pairing isn't open on the device. Choose Pair a Device there first.".to_owned()
        }
        NetError::PairingRefused(PairRefusal::TooManyAttempts) => {
            "Too many wrong PINs closed pairing. Choose Pair a Device on the device again."
                .to_owned()
        }
        NetError::Resolve { .. } => format!("Could not find {address} on the network."),
        error if error.is_unanswered() => format!(
            "Nothing answered at {address}. Check the address and that DeskStream Host runs on the device."
        ),
        error => capitalized(&error.to_string()),
    }
}

/// A lower-case reason as a sentence on its own.
pub fn capitalized(reason: &str) -> String {
    let mut chars = reason.chars();
    match chars.next() {
        Some(first) => {
            let mut sentence: String = first.to_uppercase().chain(chars).collect();
            if !sentence.ends_with('.') {
                sentence.push('.');
            }
            sentence
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use deskstream_net::identity::Fingerprint;
    use deskstream_proto::control::Os;

    use super::*;

    fn entry() -> HostEntry {
        HostEntry::new(
            KnownHost {
                name: "Studio".into(),
                address: "192.168.1.31".into(),
                fingerprint: Fingerprint([1; 32]),
            },
            None,
            Notes::default(),
        )
    }

    fn presence(streaming: Streaming) -> Observation {
        Observation::Presence(Presence {
            protocol: PROTOCOL_VERSION,
            host_name: "Mac Studio".into(),
            streaming,
            displays: Vec::new(),
            os: Os::MacOs,
            makes_displays: false,
            machine: Some(Machine::Compact),
        })
    }

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + seconds)
    }

    fn timed_out() -> NetError {
        NetError::Connection(quinn_timed_out())
    }

    fn quinn_timed_out() -> quinn::ConnectionError {
        quinn::ConnectionError::TimedOut
    }

    #[test]
    fn a_nickname_names_the_card_and_the_tray_and_own_settings_show() {
        let mut host = entry();
        host.observe(presence(Streaming::Nobody), at(0));
        host.nickname = Some("Edit suite".into());
        host.overrides = "Own settings: H.264 4:2:0".into();
        let row = host.row(at(0));
        assert_eq!(row.name, "Edit suite");
        assert_eq!(row.overrides, "Own settings: H.264 4:2:0");
        assert_eq!(host.tray_title(), "Connect to Edit suite");
        assert_eq!(host.given_name(), "Mac Studio");
    }

    #[test]
    fn an_answering_mac_shows_its_round_trip_under_its_own_name() {
        let mut host = entry();
        host.observe(presence(Streaming::Nobody), at(0));
        assert_eq!(host.row(at(0)).status, "ONLINE");
        for ms in [1.2, 0.8, 14.6] {
            host.observe(
                Observation::RoundTrip(Duration::from_secs_f64(ms / 1e3)),
                at(1),
            );
        }
        let row = host.row(at(1));
        assert_eq!(row.name, "Mac Studio");
        assert_eq!(row.machine, Glyph::Compact);
        assert_eq!(row.status, "");
        assert!((row.reading - 14.6).abs() < 1e-3, "{}", row.reading);
        assert_eq!(row.action_glyph, Glyph::Play);
        assert!(row.history.starts_with('M'));
        assert_eq!(row.history.matches('L').count(), 2);
        assert!(row.can_act);
        assert_eq!(host.tray_title(), "Connect to Mac Studio");
    }

    #[test]
    fn a_mac_still_being_checked_can_be_connected_to_at_once() {
        let mut host = entry();
        let row = host.row(at(0));
        assert_eq!(row.status, "CHECKING");
        assert_eq!(
            (row.action.as_str(), row.action_glyph),
            ("Connect", Glyph::Play)
        );
        assert!(row.can_act);
        assert_eq!(host.action(), Some(Action::Connect));
        assert_eq!(host.tray_title(), "Connect to Studio");
        // Connecting before the first answer shows the session starting, not the check.
        host.session_here = true;
        assert_eq!(host.row(at(0)).status, "CONNECTING");
        assert_eq!(host.action(), Some(Action::Disconnect));
        // A slow link may still answer, so a check that takes long leaves Connect alone.
        host.session_here = false;
        host.observe(Observation::Unanswered, at(2));
        let row = host.row(at(2));
        assert_eq!(
            (row.status.as_str(), row.glyph),
            ("OFFLINE", Glyph::WifiOff)
        );
        assert_eq!(row.detail, "Not answering yet");
        assert!(row.can_act);
        assert_eq!(host.action(), Some(Action::Connect));
        assert_eq!(host.tray_title(), "Connect to Studio");
        // A device that turns out not to answer cannot be connected to until it does.
        host.observe(Observation::Failed(timed_out()), at(5));
        assert_eq!(host.action(), Some(Action::CheckAgain));
        assert_eq!(host.tray_title(), "Studio (offline)");
        host.check_again();
        assert_eq!(host.row(at(5)).status, "CHECKING");
    }

    #[test]
    fn the_graph_keeps_the_last_eight_round_trips() {
        let mut host = entry();
        host.observe(presence(Streaming::Nobody), at(0));
        for ms in 1..=12 {
            host.observe(Observation::RoundTrip(Duration::from_millis(ms)), at(ms));
        }
        let row = host.row(at(12));
        assert!((row.reading - 12.0).abs() < 1e-3, "{}", row.reading);
        assert_eq!(row.history.matches(['M', 'L']).count(), HISTORY);
        // Drawn from zero: the oldest kept, 5 ms, sits five twelfths up.
        assert!(row.history.starts_with("M0.0 11.3"), "{}", row.history);
        assert!(row.history.ends_with("L56.0 2.0"), "{}", row.history);
    }

    #[test]
    fn a_steady_link_draws_flat() {
        let mut host = entry();
        host.observe(presence(Streaming::Nobody), at(0));
        for us in [1_150, 1_200, 1_250] {
            host.observe(Observation::RoundTrip(Duration::from_micros(us)), at(1));
        }
        let history = host.row(at(1)).history;
        let heights: Vec<f32> = history
            .split(['M', 'L'])
            .filter_map(|point| point.split_whitespace().nth(1)?.parse().ok())
            .collect();
        let spread = heights.iter().copied().fold(f32::MIN, f32::max)
            - heights.iter().copied().fold(f32::MAX, f32::min);
        assert!(spread < 1.0, "{history}");
    }

    #[test]
    fn a_mac_streaming_elsewhere_can_be_taken_over() {
        let mut host = entry();
        host.observe(presence(Streaming::Other("LAPTOP".into())), at(0));
        let row = host.row(at(0));
        assert_eq!(row.status, "IN USE");
        assert_eq!(row.detail, "Streaming to LAPTOP");
        assert_eq!(row.action, "Take over");
        assert_eq!(row.action_glyph, Glyph::Swap);
        assert_eq!(row.glyph, Glyph::Cast);
        assert!(row.can_act);
        assert_eq!(host.tray_title(), "Take over Mac Studio");
    }

    #[test]
    fn this_pcs_own_session_goes_from_connecting_to_streaming_and_can_be_ended() {
        let mut host = entry();
        host.observe(presence(Streaming::Nobody), at(0));
        host.session_here = true;
        assert_eq!(host.row(at(0)).status, "CONNECTING");
        assert_eq!(host.action(), Some(Action::Disconnect));
        host.observe(presence(Streaming::You), at(1));
        let row = host.row(at(1));
        assert_eq!(row.status, "STREAMING");
        assert_eq!(row.detail, "Streaming on this PC");
        assert_eq!(row.action, "Disconnect");
        assert_eq!(row.action_glyph, Glyph::Power);
        assert!(!row.action_primary);
        assert!(row.can_act);
        assert_eq!(host.tray_title(), "Disconnect from Mac Studio");
    }

    #[test]
    fn a_session_from_a_terminal_cannot_be_ended_from_the_card() {
        let mut host = entry();
        host.observe(presence(Streaming::You), at(0));
        let row = host.row(at(0));
        assert_eq!(row.status, "STREAMING");
        assert_eq!(row.action, "");
        assert!(!row.can_act);
        assert_eq!(host.tray_title(), "Mac Studio (connected)");
    }

    #[test]
    fn a_mac_that_stops_answering_says_when_it_was_last_seen() {
        let mut host = entry();
        host.observe(Observation::Failed(timed_out()), at(0));
        assert_eq!(host.row(at(0)).detail, "Not answering");
        host.observe(presence(Streaming::Nobody), at(10));
        host.observe(Observation::Failed(timed_out()), at(20));
        let row = host.row(at(10 + 180));
        assert_eq!(row.status, "OFFLINE");
        assert_eq!(row.detail, "Last seen 3 min ago");
        assert_eq!(row.action, "Check again");
        assert!(row.can_act && !row.action_primary);
        assert!(!host.is_online());
    }

    #[test]
    fn refusals_say_what_to_do() {
        let mut host = entry();
        host.observe(
            Observation::Failed(NetError::Closed(CloseCode::NotPaired)),
            at(0),
        );
        let row = host.row(at(0));
        assert_eq!(row.status, "NOT PAIRED");
        assert_eq!(row.glyph, Glyph::LinkBroken);
        assert_eq!(row.action, "Pair again");
        assert_eq!(row.action_glyph, Glyph::Link);
        assert_eq!(host.action(), Some(Action::PairAgain));
        host.observe(
            Observation::Failed(NetError::VersionMismatch { host: None }),
            at(0),
        );
        assert_eq!(host.row(at(0)).detail, "Update DeskStream on the device");
        host.observe(
            Observation::Failed(NetError::VersionMismatch {
                host: Some(PROTOCOL_VERSION + 1),
            }),
            at(0),
        );
        assert_eq!(host.row(at(0)).detail, "Update DeskStream on this PC");
        host.observe(
            Observation::Failed(NetError::Protocol("the host sent a malformed reply")),
            at(0),
        );
        let row = host.row(at(0));
        assert_eq!(row.status, "PROBLEM");
        assert_eq!(
            row.detail,
            "Protocol error: the host sent a malformed reply."
        );
    }

    #[test]
    fn compatible_version_difference_stays_connectable_with_update_hint() {
        let mut host = entry();
        host.observe(
            Observation::Presence(Presence {
                protocol: PROTOCOL_VERSION - 1,
                host_name: "Studio Mac".into(),
                streaming: Streaming::Nobody,
                os: deskstream_proto::control::Os::MacOs,
                machine: Some(Machine::Compact),
                displays: Vec::new(),
                makes_displays: true,
            }),
            at(0),
        );
        assert!(host.is_online());
        assert_eq!(host.action(), Some(Action::Connect));
        let row = host.row(at(0));
        assert!(row.can_act);
        assert_eq!(row.detail, "192.168.1.31 · Update available on the device");

        host.observe(
            Observation::Presence(Presence {
                protocol: PROTOCOL_VERSION + 2,
                host_name: "Studio Mac".into(),
                streaming: Streaming::Nobody,
                os: deskstream_proto::control::Os::MacOs,
                machine: Some(Machine::Compact),
                displays: Vec::new(),
                makes_displays: true,
            }),
            at(1),
        );
        assert!(host.is_online());
        assert_eq!(host.action(), Some(Action::Connect));
        assert_eq!(
            host.row(at(1)).detail,
            format!(
                "192.168.1.31 · Update available on {}",
                deskstream_client::this_computer()
            )
        );
    }

    #[test]
    fn pairing_failures_say_what_to_do() {
        let address = "192.168.1.31";
        assert!(
            pairing_failure(address, &NetError::PairingRefused(PairRefusal::WrongPin))
                .starts_with("The PIN is wrong.")
        );
        assert_eq!(
            pairing_failure(address, &timed_out()),
            "Nothing answered at 192.168.1.31. Check the address and that DeskStream Host runs on the device."
        );
        assert_eq!(
            pairing_failure(address, &NetError::HostNotAuthenticated),
            "Pairing failed: the host did not prove it knows the PIN."
        );
    }

    #[test]
    fn times_read_as_plain_phrases() {
        assert_eq!(ago(at(30), at(0)), "just now");
        assert_eq!(ago(at(150), at(0)), "2 min ago");
        assert_eq!(ago(at(7_200), at(0)), "2 h ago");
        assert_eq!(ago(at(100_000), at(0)), "yesterday");
        assert_eq!(ago(at(400_000), at(0)), "4 days ago");
        // A clock that went backwards reads as now, not as an error.
        assert_eq!(ago(at(0), at(60)), "just now");
    }

    #[test]
    fn the_reading_takes_the_tone_of_its_latest_round_trip() {
        let mut host = entry();
        host.observe(presence(Streaming::Nobody), at(0));
        for (us, tone) in [
            (600, Tone::Ok),
            (14_999, Tone::Ok),
            (15_000, Tone::Warn),
            (49_999, Tone::Warn),
            (50_000, Tone::Error),
            (80_000, Tone::Error),
            // Back to healthy at once: the latest sample decides, not the graph.
            (700, Tone::Ok),
        ] {
            host.observe(Observation::RoundTrip(Duration::from_micros(us)), at(1));
            let row = host.row(at(1));
            assert_eq!(row.status, "");
            assert_eq!(row.tone, tone, "{us} µs");
        }
    }

    #[test]
    fn a_mac_that_never_said_its_kind_draws_as_a_monitor() {
        let host = entry();
        assert_eq!(host.row(at(0)).machine, Glyph::Monitor);
        let mut host = HostEntry::new(
            host.known.clone(),
            None,
            Notes {
                machine: Some(Machine::Laptop),
                stream: None,
            },
        );
        assert_eq!(host.row(at(0)).machine, Glyph::Laptop);
        host.observe(
            Observation::Presence(Presence {
                protocol: PROTOCOL_VERSION,
                host_name: "Mac Pro".into(),
                streaming: Streaming::Nobody,
                displays: Vec::new(),
                os: Os::MacOs,
                makes_displays: false,
                machine: Some(Machine::Tower),
            }),
            at(0),
        );
        assert_eq!(host.row(at(0)).machine, Glyph::Tower);
    }

    #[test]
    fn the_last_stream_shows_only_once_a_session_ran() {
        let mut host = entry();
        assert_eq!(host.row(at(0)).format, "");
        host.last_stream = Some(Format {
            video: deskstream_proto::control::VideoFormat::HevcMain444_10,
            width: 2560,
            height: 1440,
            fps: 60,
        });
        assert_eq!(
            host.row(at(0)).format,
            "HEVC 4:4:4 10-bit · 2560×1440 · 60 Hz"
        );
    }

    #[test]
    fn each_status_carries_its_glyph() {
        let mut host = entry();
        assert_eq!(host.row(at(0)).glyph, Glyph::Loader);
        host.observe(presence(Streaming::Nobody), at(0));
        assert_eq!(host.row(at(0)).glyph, Glyph::Wifi);
        host.observe(Observation::Failed(timed_out()), at(0));
        assert_eq!(host.row(at(0)).glyph, Glyph::WifiOff);
        host.observe(
            Observation::Failed(NetError::VersionMismatch { host: None }),
            at(0),
        );
        assert_eq!(host.row(at(0)).glyph, Glyph::ArrowUp);
        host.observe(
            Observation::Failed(NetError::Protocol("the host sent a malformed reply")),
            at(0),
        );
        assert_eq!(host.row(at(0)).glyph, Glyph::Alert);
        host.observe(presence(Streaming::Nobody), at(0));
        host.session_here = true;
        assert_eq!(host.row(at(0)).glyph, Glyph::Loader);
        host.observe(presence(Streaming::You), at(0));
        assert_eq!(host.row(at(0)).glyph, Glyph::Cast);
    }
}
