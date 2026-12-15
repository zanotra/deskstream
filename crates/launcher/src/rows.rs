//! What the launcher knows about each paired Mac, and how its card says it.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use macstream_net::NetError;
use macstream_net::store::KnownHost;
use macstream_proto::control::{PairRefusal, Presence, Streaming};
use macstream_proto::{CloseCode, PROTOCOL_VERSION};

use crate::ui::{HostRow, Tone};

/// Round trips the card's graph shows, one a second.
const HISTORY: usize = 8;
/// The graph's box, in the path's own units.
const GRAPH_WIDTH: f32 = 56.0;
const GRAPH_HEIGHT: f32 = 20.0;
/// The least round trip the graph's height stands for, so a steady link draws flat instead of
/// magnifying a few microseconds of jitter.
const GRAPH_FLOOR: Duration = Duration::from_millis(2);

/// What a presence watch saw.
#[derive(Debug)]
pub enum Observation {
    Presence(Presence),
    RoundTrip(Duration),
    /// The watch could not start, or it ended.
    Failed(NetError),
}

#[derive(Clone, Debug, PartialEq)]
enum Reach {
    Checking,
    Answering {
        streaming: Streaming,
    },
    /// Not answering. `seen` is when it last did, if it has since the launcher started.
    Away {
        seen: Option<SystemTime>,
    },
    NotPaired,
    /// The Mac's protocol version, None when it is too old to say.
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
    /// The Mac forgot this PC: pair with it again.
    PairAgain,
}

/// One paired Mac in the launcher.
#[derive(Debug)]
pub struct HostEntry {
    pub known: KnownHost,
    /// The name the Mac gives now, which may have changed since pairing.
    name: Option<String>,
    reach: Reach,
    round_trips: VecDeque<Duration>,
    last_seen: Option<SystemTime>,
    pub last_used: Option<SystemTime>,
    /// This launcher is running a session with the Mac.
    pub session_here: bool,
}

impl HostEntry {
    pub fn new(known: KnownHost, last_used: Option<SystemTime>) -> Self {
        Self {
            known,
            name: None,
            reach: Reach::Checking,
            round_trips: VecDeque::with_capacity(HISTORY),
            last_seen: None,
            last_used,
            session_here: false,
        }
    }

    pub fn name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.known.name)
    }

    pub fn observe(&mut self, observation: Observation, now: SystemTime) {
        match observation {
            Observation::Presence(presence) => {
                self.name = Some(presence.host_name);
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
            Observation::Failed(error) => {
                self.round_trips.clear();
                self.reach = match error {
                    NetError::Closed(CloseCode::NotPaired) => Reach::NotPaired,
                    NetError::VersionMismatch { host } => Reach::Outdated { host },
                    NetError::Closed(CloseCode::VersionMismatch) => Reach::Outdated { host: None },
                    // A Mac that sleeps, quits macstream or leaves the network all look alike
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

    /// Whether the Mac answers right now.
    pub fn is_online(&self) -> bool {
        matches!(self.reach, Reach::Answering { .. })
    }

    /// Whether the Mac is streaming to this PC, as far as either side knows.
    fn streaming_here(&self) -> bool {
        self.session_here
            || matches!(
                self.reach,
                Reach::Answering {
                    streaming: Streaming::You
                }
            )
    }

    /// What the card's primary button can do now, if anything.
    pub fn action(&self) -> Option<Action> {
        match &self.reach {
            _ if self.streaming_here() => None,
            Reach::Answering { .. } => Some(Action::Connect),
            Reach::NotPaired => Some(Action::PairAgain),
            _ => None,
        }
    }

    /// The tray menu's entry for this Mac.
    pub fn tray_title(&self) -> String {
        match &self.reach {
            _ if self.streaming_here() => format!("{} (connected)", self.name()),
            Reach::Answering {
                streaming: Streaming::Other(_),
            } => format!("Take over {}", self.name()),
            Reach::Answering { .. } => format!("Connect to {}", self.name()),
            _ => format!("{} (offline)", self.name()),
        }
    }

    pub fn row(&self, now: SystemTime) -> HostRow {
        let address = self.known.address.as_str();
        let mut row = HostRow {
            name: self.name().into(),
            address: address.into(),
            detail: address.into(),
            footnote: match self.last_used {
                Some(used) => format!("Last used {}", ago(now, used)),
                None => "Not used yet".to_owned(),
            }
            .into(),
            action: match self.action() {
                Some(Action::PairAgain) => "Pair again",
                // Nothing to offer while streaming here; elsewhere a disabled Connect says why.
                None if self.streaming_here() => "",
                _ => "Connect",
            }
            .into(),
            can_act: self.action().is_some(),
            ..HostRow::default()
        };
        let (status, tone) = match &self.reach {
            Reach::Answering {
                streaming: Streaming::You,
            } => {
                row.detail = "Streaming on this PC".into();
                ("Streaming", Tone::Warn)
            }
            // Until the Mac reports the session it is still starting.
            _ if self.session_here => ("Connecting", Tone::Neutral),
            Reach::Checking => ("Checking", Tone::Neutral),
            Reach::Answering {
                streaming: Streaming::Nobody,
            } => {
                if let Some(latest) = self.round_trips.back() {
                    row.reading = milliseconds(*latest).into();
                    row.history = graph(&self.round_trips).into();
                    ("", Tone::Neutral)
                } else {
                    ("Online", Tone::Ok)
                }
            }
            Reach::Answering {
                streaming: Streaming::Other(client),
            } => {
                row.detail = format!("Streaming to {client}").into();
                row.action = "Take over".into();
                ("In use", Tone::Warn)
            }
            Reach::Away { seen } => {
                row.detail = match seen {
                    Some(seen) => format!("Last seen {}", ago(now, *seen)),
                    None => "Not answering".to_owned(),
                }
                .into();
                ("Offline", Tone::Neutral)
            }
            Reach::NotPaired => {
                row.detail = "This Mac forgot this PC. Pair it again.".into();
                ("Not paired", Tone::Error)
            }
            Reach::Outdated { host } => {
                row.detail = match host {
                    Some(host) if *host > PROTOCOL_VERSION => "Update macstream on this PC",
                    _ => "Update macstream on the Mac",
                }
                .into();
                ("Update", Tone::Warn)
            }
            Reach::Failed(reason) => {
                row.detail = capitalized(reason).into();
                ("Problem", Tone::Error)
            }
        };
        row.status = status.to_uppercase().into();
        row.tone = tone;
        row
    }
}

/// A round trip in milliseconds, to a tenth below 100.
fn milliseconds(round_trip: Duration) -> String {
    let ms = round_trip.as_secs_f64() * 1e3;
    if ms < 100.0 {
        format!("{ms:.1}")
    } else {
        format!("{ms:.0}")
    }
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
            "The PIN is wrong. Check the six digits the Mac shows and try again.".to_owned()
        }
        NetError::PairingRefused(PairRefusal::NotPairing) => {
            "Pairing isn't open on the Mac. Choose Pair a Device there first.".to_owned()
        }
        NetError::PairingRefused(PairRefusal::TooManyAttempts) => {
            "Too many wrong PINs closed pairing. Choose Pair a Device on the Mac again.".to_owned()
        }
        NetError::Resolve { .. } => format!("Could not find {address} on the network."),
        error if error.is_unanswered() => format!(
            "Nothing answered at {address}. Check the address and that macstream runs on the Mac."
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

    use macstream_net::identity::Fingerprint;

    use super::*;

    fn entry() -> HostEntry {
        HostEntry::new(
            KnownHost {
                name: "Studio".into(),
                address: "192.168.1.31".into(),
                fingerprint: Fingerprint([1; 32]),
            },
            None,
        )
    }

    fn presence(streaming: Streaming) -> Observation {
        Observation::Presence(Presence {
            protocol: PROTOCOL_VERSION,
            host_name: "Mac Studio".into(),
            streaming,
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
    fn an_answering_mac_shows_its_round_trip_under_its_own_name() {
        let mut host = entry();
        assert_eq!(host.row(at(0)).status, "CHECKING");
        assert_eq!(host.action(), None);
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
        assert_eq!(row.status, "");
        assert_eq!(row.reading, "14.6");
        assert!(row.history.starts_with('M'));
        assert_eq!(row.history.matches('L').count(), 2);
        assert!(row.can_act);
        assert_eq!(host.tray_title(), "Connect to Mac Studio");
    }

    #[test]
    fn the_graph_keeps_the_last_eight_round_trips() {
        let mut host = entry();
        host.observe(presence(Streaming::Nobody), at(0));
        for ms in 1..=12 {
            host.observe(Observation::RoundTrip(Duration::from_millis(ms)), at(ms));
        }
        let row = host.row(at(12));
        assert_eq!(row.reading, "12.0");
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
        assert!(row.can_act);
        assert_eq!(host.tray_title(), "Take over Mac Studio");
    }

    #[test]
    fn this_pcs_own_session_goes_from_connecting_to_streaming() {
        let mut host = entry();
        host.observe(presence(Streaming::Nobody), at(0));
        host.session_here = true;
        assert_eq!(host.row(at(0)).status, "CONNECTING");
        assert_eq!(host.action(), None);
        host.observe(presence(Streaming::You), at(1));
        let row = host.row(at(1));
        assert_eq!(row.status, "STREAMING");
        assert_eq!(row.detail, "Streaming on this PC");
        // No primary button: there is nothing to start.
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
        assert!(!row.can_act);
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
        assert_eq!(row.action, "Pair again");
        assert_eq!(host.action(), Some(Action::PairAgain));
        host.observe(
            Observation::Failed(NetError::VersionMismatch { host: None }),
            at(0),
        );
        assert_eq!(host.row(at(0)).detail, "Update macstream on the Mac");
        host.observe(
            Observation::Failed(NetError::VersionMismatch {
                host: Some(PROTOCOL_VERSION + 1),
            }),
            at(0),
        );
        assert_eq!(host.row(at(0)).detail, "Update macstream on this PC");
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
    fn pairing_failures_say_what_to_do() {
        let address = "192.168.1.31";
        assert!(
            pairing_failure(address, &NetError::PairingRefused(PairRefusal::WrongPin))
                .starts_with("The PIN is wrong.")
        );
        assert_eq!(
            pairing_failure(address, &timed_out()),
            "Nothing answered at 192.168.1.31. Check the address and that macstream runs on the Mac."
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
    fn sub_100_ms_round_trips_keep_a_decimal() {
        assert_eq!(milliseconds(Duration::from_micros(760)), "0.8");
        assert_eq!(milliseconds(Duration::from_millis(250)), "250");
    }
}
