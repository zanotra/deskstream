//! How a connection carries video frames, as told by when the client acknowledges each. It sends
//! them in the order they were written, so it is a pipe that carries one after another.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use deskstream_proto::control::Slot;

/// How long past its round trip a frame may go unacknowledged before the next one waits.
const BUDGET: Duration = Duration::from_millis(100);
/// The most a keyframe may add to [`BUDGET`], which is also what one gets while nothing says how
/// fast the link is.
const KEYFRAME_BUDGET: Duration = Duration::from_secs(1);
/// A frame that waited no longer than this for the ones before it found the link free. The client
/// may hold an acknowledgement back for 25 ms.
const FREE: Duration = Duration::from_millis(30);
/// How long a round trip counts as the shortest. Other traffic can fill the network's queues for
/// good, and what it adds is then part of the trip, not something this video could avoid.
pub(crate) const TRIP_LASTS: Duration = Duration::from_secs(2);
/// How many arrivals it takes to say how long what is queued will need.
const TELLING: usize = 4;
/// How far back the link's speed is measured.
const RECENT: Duration = Duration::from_millis(300);

/// How a frame arrived.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Arrival {
    pub written: Instant,
    /// How long it waited for the frames before it, when it did.
    pub waited: Option<Duration>,
    /// Whether it waited on this machine, for the network to take the ones before it, rather
    /// than in the network, where other traffic may have been what it waited for.
    pub held: bool,
    /// The bits a second the link carried lately while it had frames to carry.
    pub speed: f64,
}

struct Sent {
    slot: Slot,
    at: Instant,
    bytes: usize,
}

struct Carried {
    slot: Slot,
    at: Instant,
    bytes: usize,
    /// How long the link was busy with it.
    took: Duration,
}

/// The shortest round trip of the last [`TRIP_LASTS`] to twice that.
struct Trip {
    since: Instant,
    shortest: Duration,
    before: Duration,
}

impl Trip {
    fn shortest(&self) -> Duration {
        self.shortest.min(self.before)
    }

    fn measure(&mut self, now: Instant, trip: Duration) {
        let age = now - self.since;
        if age >= TRIP_LASTS {
            *self = Self {
                since: now,
                shortest: trip,
                before: if age < TRIP_LASTS * 2 {
                    self.shortest
                } else {
                    trip
                },
            };
        }
        self.shortest = self.shortest.min(trip);
    }
}

pub(crate) struct Pipe {
    trip: Trip,
    /// Frames written and not acknowledged, by number.
    waiting: BTreeMap<u64, Sent>,
    /// Frames written so far.
    written: u64,
    /// When the client last acknowledged a frame.
    free_at: Instant,
    recent: VecDeque<Carried>,
    /// Bits a second, from the last time frames arrived.
    speed: Option<f64>,
    /// The bytes of the keyframes the link has not caught up from yet, and the last one's number.
    keyframes: usize,
    last_keyframe: u64,
}

impl Pipe {
    /// `trip` is the connection's round trip now, as in [`Pipe::acknowledge`].
    pub fn new(now: Instant, trip: Duration) -> Self {
        Self {
            trip: Trip {
                since: now,
                shortest: trip,
                before: trip,
            },
            waiting: BTreeMap::new(),
            written: 0,
            free_at: now,
            recent: VecDeque::new(),
            speed: None,
            keyframes: 0,
            last_keyframe: 0,
        }
    }

    /// Frames written so far, which is also the next one's number.
    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn write(&mut self, now: Instant, slot: Slot, bytes: usize, keyframe: bool) -> u64 {
        let number = self.written;
        if self.waiting.is_empty() {
            self.keyframes = 0;
        }
        if keyframe {
            self.keyframes += bytes;
            self.last_keyframe = number;
        }
        self.waiting.insert(
            number,
            Sent {
                slot,
                at: now,
                bytes,
            },
        );
        self.written += 1;
        number
    }

    /// Takes in that the client has all of frame `number`. `trip` is what a packet's round trip
    /// takes now, which leaves out any wait before it was sent. None when that says nothing about
    /// how the link keeps up.
    pub fn acknowledge(&mut self, now: Instant, trip: Duration, number: u64) -> Option<Arrival> {
        let sent = self.waiting.remove(&number)?;
        self.trip.measure(now, trip);
        let reached = sent.at + self.trip.shortest();
        let held = self.free_at.saturating_duration_since(sent.at + trip) > FREE;
        let started = self.free_at.max(reached);
        self.free_at = now;
        self.forget(now);
        self.recent.push_back(Carried {
            slot: sent.slot,
            at: now,
            bytes: sent.bytes,
            took: now.saturating_duration_since(started),
        });
        let speed = speed(self.recent.iter());
        self.speed = Some(speed);
        // Its acknowledgement was only taken in before that of a frame it waited for.
        if !self.has_delivered(number) {
            return None;
        }
        let waited = started - reached;
        let waited = (waited > FREE).then_some(waited);
        if number > self.last_keyframe && waited.is_none() {
            self.keyframes = 0;
        }
        Some(Arrival {
            written: sent.at,
            waited,
            held,
            speed,
        })
    }

    fn forget(&mut self, now: Instant) {
        while self
            .recent
            .front()
            .is_some_and(|carried| now - carried.at > RECENT)
        {
            self.recent.pop_front();
        }
    }

    /// The bits a second the link carried lately of stream `slot`.
    pub fn carried(&self, now: Instant, slot: Slot) -> f64 {
        let Some(first) = self.recent.front() else {
            return 0.0;
        };
        let time = (now - first.at + first.took).as_secs_f64();
        let bytes: usize = self
            .recent
            .iter()
            .filter(|carried| carried.slot == slot)
            .map(|carried| carried.bytes)
            .sum();
        if time > 0.0 {
            bytes as f64 * 8.0 / time
        } else {
            0.0
        }
    }

    /// The mean bytes of stream `slot`'s frames that arrived lately.
    pub fn frame(&self, slot: Slot) -> f64 {
        let frames = || self.recent.iter().filter(|carried| carried.slot == slot);
        let bytes: usize = frames().map(|carried| carried.bytes).sum();
        bytes as f64 / frames().count().max(1) as f64
    }

    /// Whether the link is too far behind for another frame. Every frame behind a keyframe waits
    /// for all of it, on a slow link for longer than the budget. Without the time the link needs
    /// for it added, each keyframe would leave the link late and ask for another.
    pub fn is_late(&self, now: Instant) -> bool {
        let Some(oldest) = self.waiting.values().next() else {
            return false;
        };
        let keyframes = match self.speed {
            _ if self.keyframes == 0 => Duration::ZERO,
            Some(speed) => Duration::try_from_secs_f64(self.keyframes as f64 * 8.0 / speed)
                .unwrap_or(KEYFRAME_BUDGET),
            None => KEYFRAME_BUDGET,
        };
        let budget = BUDGET + keyframes.min(KEYFRAME_BUDGET);
        if now.saturating_duration_since(oldest.at) > self.trip.shortest() + budget {
            return true;
        }
        // The oldest says how far behind the link was when it was written. What is queued says
        // how long the next one would take, sooner, when the link carries much less than it gets.
        if self.recent.len() < TELLING {
            return false;
        }
        // While QUIC still speeds up, after a quiet spell, the latest arrivals say it better.
        let queued: usize = self.waiting.values().map(|sent| sent.bytes).sum();
        let latest = self.recent.iter().skip(self.recent.len() / 2);
        let speed = speed(self.recent.iter()).max(speed(latest));
        // A round trip of them is not waiting but on its way.
        let budget = self.trip.shortest() + budget + FREE;
        queued as f64 * 8.0 / speed > budget.as_secs_f64()
    }

    /// Whether every frame before number `written` has arrived.
    pub fn has_delivered(&self, written: u64) -> bool {
        self.waiting
            .keys()
            .next()
            .is_none_or(|&oldest| oldest >= written)
    }
}

/// The bits a second at which the link carried `frames` while it was busy with them.
fn speed<'a>(frames: impl Iterator<Item = &'a Carried>) -> f64 {
    let (bytes, busy) = frames.fold((0, Duration::ZERO), |(bytes, busy), carried| {
        (bytes + carried.bytes, busy + carried.took)
    });
    // An acknowledgement no later than the round trip says nothing slowed the frame down.
    bytes as f64 * 8.0 / busy.as_secs_f64().max(1e-6)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRIP: Duration = Duration::from_millis(10);

    fn after(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn a_frame_waits_once_the_one_before_is_past_the_budget() {
        let start = Instant::now();
        let mut pipe = Pipe::new(start, TRIP);
        assert!(!pipe.is_late(after(start, 5000)), "nothing is on its way");
        let first = pipe.write(start, 0, 1000, false);
        assert!(!pipe.is_late(after(start, 110)));
        assert!(pipe.is_late(after(start, 111)));
        let behind = pipe.written();
        assert!(!pipe.has_delivered(behind));
        pipe.acknowledge(after(start, 120), TRIP, first);
        assert!(!pipe.is_late(after(start, 121)));
        assert!(pipe.has_delivered(behind));
    }

    #[test]
    fn a_keyframe_adds_the_time_the_link_needs_for_it() {
        let start = Instant::now();
        let mut pipe = Pipe::new(start, TRIP);
        // 1 MB in 100 ms.
        let first = pipe.write(start, 0, 1_000_000, false);
        pipe.acknowledge(after(start, 110), TRIP, first);
        pipe.write(after(start, 200), 0, 2_000_000, true);
        let behind = pipe.write(after(start, 210), 0, 1000, false);
        assert!(!pipe.is_late(after(start, 505)));
        assert!(pipe.is_late(after(start, 515)));
        // What comes behind it had to wait for it too, so the allowance outlasts the keyframe.
        pipe.acknowledge(after(start, 410), TRIP, behind - 1);
        assert!(!pipe.is_late(after(start, 505)));
        pipe.acknowledge(after(start, 411), TRIP, behind);
        pipe.write(after(start, 600), 0, 1000, false);
        assert!(pipe.is_late(after(start, 715)));
    }

    #[test]
    fn frames_wait_as_soon_as_the_queue_is_longer_than_the_budget() {
        let start = Instant::now();
        let mut pipe = Pipe::new(start, TRIP);
        for frame in 0..4 {
            let number = pipe.write(after(start, frame * 100), 0, 100_000, false);
            // 100 kB in 40 ms.
            pipe.acknowledge(after(start, frame * 100 + 50), TRIP, number);
        }
        let now = after(start, 400);
        for _ in 0..3 {
            pipe.write(now, 0, 100_000, false);
            assert!(!pipe.is_late(now));
        }
        pipe.write(now, 0, 100_000, false);
        assert!(pipe.is_late(now));
    }

    #[test]
    fn a_wait_counts_from_the_shortest_trip_until_a_longer_one_lasts() {
        let start = Instant::now();
        let mut pipe = Pipe::new(start, TRIP);
        let longer = TRIP + Duration::from_millis(60);
        let mut waits = Vec::new();
        for frame in 0..60 {
            let at = after(start, frame * 100);
            // Written together, so the second waits for the first at least.
            let (first, second) = (
                pipe.write(at, 0, 1000, false),
                pipe.write(at, 0, 1000, false),
            );
            pipe.acknowledge(at + longer, longer, first);
            let arrival = pipe.acknowledge(at + longer, longer, second).unwrap();
            assert!(!arrival.held, "it waited in the network");
            waits.push(arrival.waited.is_some());
        }
        assert!(waits[..20].iter().all(|&waited| waited));
        assert!(waits[40..].iter().all(|&waited| !waited));
    }

    #[test]
    fn an_acknowledgement_ahead_of_an_older_one_tells_nothing() {
        let start = Instant::now();
        let mut pipe = Pipe::new(start, TRIP);
        let keyframe = pipe.write(start, 0, 1_000_000, true);
        let next = pipe.write(start, 0, 1000, false);
        let last = pipe.write(start, 0, 1000, false);
        let now = after(start, 200);
        assert!(pipe.acknowledge(now, TRIP, next).is_none());
        assert!(pipe.acknowledge(now, TRIP, keyframe).is_some());
        let arrival = pipe.acknowledge(now, TRIP, last).unwrap();
        assert_eq!(arrival.waited, Some(Duration::from_millis(190)));
        assert!(arrival.held);
        assert!(pipe.acknowledge(now, TRIP, last).is_none(), "counted twice");
    }
}
