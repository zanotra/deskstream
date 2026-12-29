//! How much of its bitrate each of a session's streams may use, from how the link keeps up with
//! them.

use std::time::{Duration, Instant};

use crate::pipe::{Arrival, TRIP_LASTS};

/// The least part of its bitrate a stream is held to. Below a quarter the Mac's encoder drops
/// frames instead of making them smaller.
const LEAST: f64 = 0.25;
/// How long frames have to keep waiting for the ones before them to count as more than the link
/// carries. A burst passes sooner.
const PERSISTS: Duration = Duration::from_millis(150);
/// How much a queue has to shrink in that time to be left alone.
const SHRINKS: Duration = Duration::from_millis(10);
/// What the streams are cut to, of what the link carries: low enough to clear the queue that
/// showed it.
const CUT: f64 = 0.8;
/// What they then return to and stay near, of the same.
const HOLD: f64 = 0.95;
/// How long that takes. The part then grows slowly at first and ever faster, as in CUBIC, so a
/// link that stays slow is seldom overrun and one that recovers is soon used in full.
const RETURN: Duration = Duration::from_secs(6);
/// How long the link has to keep up before its speed is believed to be more than it was as it
/// fell behind, when lost packets often made it seem slower than it is.
const PROVES: Duration = Duration::from_secs(1);
/// A stream using this much of its part would use more if it could.
const HUNGRY: f64 = 0.7;
/// The smallest change worth making. An encoder can answer one with a keyframe.
const STEP: f64 = 0.04;

/// One stream's bitrate, what its picture needs and what the link carried of it lately, all in
/// bits a second.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Load {
    /// What the stream takes in full.
    pub full: f64,
    /// What it would take at its full frame rate with frames the size of its latest.
    pub needs: f64,
    pub carried: f64,
}

pub(crate) struct Rate {
    part: f64,
    /// Where the part is going after the link was overrun.
    course: Option<Course>,
    overrun_at: Option<Instant>,
    queue: Option<Queue>,
    free: Option<Free>,
}

/// From `from` to `hold` in [`RETURN`], and on from there.
struct Course {
    since: Instant,
    from: f64,
    hold: f64,
}

/// A run of frames that all waited.
struct Queue {
    since: Instant,
    /// The shortest wait since then, and in the time before.
    least: Duration,
    before: Duration,
}

/// A run of frames of which none did, and the lowest speed seen over it.
struct Free {
    since: Instant,
    speed: f64,
}

impl Rate {
    pub fn new() -> Self {
        Self {
            part: 1.0,
            course: None,
            overrun_at: None,
            queue: None,
            free: None,
        }
    }

    /// The part of its bitrate every stream may use. One part for all shares the link by what
    /// each stream takes in full, and leaves what a still one does not use to the others.
    pub fn part(&self) -> f64 {
        self.part
    }

    /// Takes in a frame that arrived now, when `loads` are what the link carries.
    pub fn arrived(&mut self, now: Instant, arrival: Arrival, loads: &[Load]) {
        let Some(waited) = arrival.waited else {
            self.queue = None;
            self.prove(now, arrival.speed, loads);
            self.grow(now);
            return;
        };
        self.free = None;
        // From before the last cut could change anything.
        if self.overrun_at.is_some_and(|at| arrival.written < at) {
            return;
        }
        let queue = self.queue.get_or_insert(Queue {
            since: now,
            least: waited,
            before: waited,
        });
        queue.least = queue.least.min(waited);
        if now - queue.since < PERSISTS {
            return;
        }
        let shrinks = queue.least + SHRINKS <= queue.before;
        *queue = Queue {
            since: now,
            least: waited,
            before: queue.least,
        };
        // A queue in the network that outlasts a cut is not made by this video, and becomes part
        // of the round trip in a while.
        let answered = self.overrun_at.is_some_and(|at| now - at < 2 * TRIP_LASTS);
        if !shrinks && (arrival.held || !answered) {
            self.cut(now, arrival.speed, loads);
        }
    }

    fn cut(&mut self, now: Instant, speed: f64, loads: &[Load]) {
        let Some(fits) = part_within(speed * CUT, loads) else {
            // The link has room for all they send, so sending less would not help.
            return;
        };
        let part = fits.min(self.part * (1.0 - STEP)).max(LEAST);
        // The frames of an almost still screen are smaller than the limit would make them, so
        // whatever delays them, it does not help. It would only blur the picture that moves next. The
        // link also seems as slow as the little it is given.
        if loads.iter().all(|load| load.needs <= part * load.full) {
            return;
        }
        self.part = part;
        self.course = Some(Course {
            since: now,
            from: self.part,
            hold: (fits / CUT * HOLD).clamp(self.part, 1.0),
        });
        self.overrun_at = Some(now);
        self.queue = None;
    }

    /// Aims higher once the link has kept up for a while and carried each frame faster than the
    /// part it is held to needs.
    fn prove(&mut self, now: Instant, speed: f64, loads: &[Load]) {
        let Some(course) = &mut self.course else {
            return;
        };
        let free = self.free.get_or_insert(Free { since: now, speed });
        free.speed = free.speed.min(speed);
        if now - free.since < PROVES {
            return;
        }
        let speed = free.speed;
        self.free = None;
        // The speed of the few bytes of a still screen says little.
        let mut hungry = false;
        let wanted: Vec<Load> = loads
            .iter()
            .map(|load| {
                let more = load.carried > HUNGRY * self.part * load.full;
                hungry |= more;
                Load {
                    carried: if more { load.full } else { load.carried },
                    ..*load
                }
            })
            .collect();
        let hold = part_within(speed * HOLD, &wanted).map_or(1.0, |part| part.min(1.0));
        if hungry && hold > course.hold.max(self.part) * (1.0 + STEP) {
            *course = Course {
                since: now,
                from: self.part,
                hold,
            };
        }
    }

    fn grow(&mut self, now: Instant) {
        let Some(course) = &self.course else {
            return;
        };
        let time = (now - course.since).as_secs_f64() / RETURN.as_secs_f64() - 1.0;
        let reach = if time < 0.0 {
            course.hold - course.from
        } else {
            course.hold * (1.0 - CUT / HOLD)
        };
        let part = course.hold + reach * time.powi(3);
        if part >= 1.0 {
            self.part = 1.0;
            self.course = None;
        } else if part >= self.part * (1.0 + STEP) {
            self.part = part;
        }
    }
}

/// The part of their bitrate at which `loads` together take `room` bits a second, when those that
/// use less than their part go on as they are. None when there is room for all they carry.
fn part_within(room: f64, loads: &[Load]) -> Option<f64> {
    let mut loads = loads.to_vec();
    loads.sort_by(|a, b| (a.carried * b.full).total_cmp(&(b.carried * a.full)));
    let mut full: f64 = loads.iter().map(|load| load.full).sum();
    let mut left = room;
    for load in loads {
        let part = left / full;
        if load.carried > part * load.full {
            return Some(part);
        }
        left -= load.carried;
        full -= load.full;
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use deskstream_proto::control::Slot;

    use super::*;
    use crate::pipe::Pipe;

    const FPS: f64 = 60.0;

    /// A stream of `full` bits a second whose picture needs no more than `needs`.
    #[derive(Clone, Copy)]
    struct Stream {
        full: f64,
        needs: f64,
    }

    const BUSY: Stream = Stream {
        full: 200e6,
        needs: f64::MAX,
    };
    const STILL: Stream = Stream {
        full: 200e6,
        needs: 1e6,
    };

    /// What one second was like.
    #[derive(Clone, Debug)]
    struct Second {
        /// Bits carried of each stream.
        carried: Vec<f64>,
        /// The longest any frame took to arrive.
        slowest: Duration,
        /// Frames held back.
        held: usize,
        cuts: usize,
        part: f64,
    }

    /// Runs `streams` for `seconds` over a link of `speed(time)` bits a second with a round trip
    /// of `trip(time)`.
    fn run(
        streams: &[Stream],
        seconds: usize,
        speed: impl Fn(f64) -> f64,
        trip: impl Fn(f64) -> f64,
    ) -> Vec<Second> {
        let start = Instant::now();
        let at = |time: f64| start + Duration::from_secs_f64(time);
        let mut pipe = Pipe::new(start, Duration::from_secs_f64(trip(0.0)));
        let mut rate = Rate::new();
        let mut free = 0.0f64;
        // When each frame on its way is acknowledged, when it was written, and its stream.
        let mut acknowledged = VecDeque::<(f64, u64, f64, usize, usize)>::new();
        let mut result = vec![
            Second {
                carried: vec![0.0; streams.len()],
                slowest: Duration::ZERO,
                held: 0,
                cuts: 0,
                part: 1.0,
            };
            seconds
        ];
        for tick in 0..seconds * FPS as usize {
            let time = tick as f64 / FPS;
            while let Some((now, number, written, slot, bytes)) =
                acknowledged.pop_front_if(|frame| frame.0 <= time)
            {
                let second = &mut result[now as usize];
                second.carried[slot] += bytes as f64 * 8.0;
                second.slowest = second.slowest.max(Duration::from_secs_f64(now - written));
                let trip = Duration::from_secs_f64(trip(now));
                if let Some(arrival) = pipe.acknowledge(at(now), trip, number) {
                    let loads: Vec<Load> = streams
                        .iter()
                        .enumerate()
                        .map(|(slot, stream)| Load {
                            full: stream.full,
                            needs: pipe.frame(slot as Slot) * 8.0 * FPS,
                            carried: pipe.carried(at(now), slot as Slot),
                        })
                        .collect();
                    let before = rate.part();
                    rate.arrived(at(now), arrival, &loads);
                    second.cuts += usize::from(rate.part() < before);
                }
                second.part = rate.part();
            }
            for (slot, stream) in streams.iter().enumerate() {
                if pipe.is_late(at(time)) {
                    result[time as usize].held += 1;
                    continue;
                }
                let bits = (stream.full * rate.part()).min(stream.needs) / FPS;
                let bytes = (bits / 8.0) as usize;
                let number = pipe.write(at(time), slot as Slot, bytes, false);
                free = free.max(time) + bits / speed(time);
                acknowledged.push_back((free + trip(time), number, time, slot, bytes));
            }
        }
        result
    }

    fn mean(seconds: &[Second], slot: usize) -> f64 {
        let sum: f64 = seconds.iter().map(|second| second.carried[slot]).sum();
        sum / seconds.len() as f64
    }

    #[test]
    fn a_slower_link_is_used_almost_in_full_and_keeps_no_queue() {
        for (link, trip) in [(60e6, 0.02), (100e6, 0.02), (150e6, 0.02), (170e6, 0.1)] {
            let seconds = run(&[BUSY], 30, |_| link, |_| trip);
            let settled = &seconds[3..];
            assert!(mean(settled, 0) > 0.85 * link, "{link}: {seconds:?}");
            for second in settled {
                let queued = second.slowest - Duration::from_secs_f64(trip);
                assert!(queued < Duration::from_millis(130), "{link}: {second:?}");
                assert_eq!(second.held, 0, "{link}: {second:?}");
            }
            let cuts: usize = settled.iter().map(|second| second.cuts).sum();
            assert!(cuts <= 3, "{link}: {cuts} cuts");
        }
    }

    #[test]
    fn a_link_that_carries_the_video_leaves_it_alone() {
        for link in [230e6, 1e9] {
            for second in run(&[BUSY], 20, |_| link, |_| 0.001) {
                assert_eq!((second.cuts, second.part), (0, 1.0), "{link}");
            }
        }
    }

    #[test]
    fn busy_streams_share_the_link_evenly() {
        let seconds = run(&[BUSY, BUSY], 20, |_| 150e6, |_| 0.02);
        let (first, second) = (mean(&seconds[3..], 0), mean(&seconds[3..], 1));
        assert!((first / second - 1.0).abs() < 0.05, "{first} {second}");
        assert!(first + second > 0.85 * 150e6, "{first} {second}");
    }

    #[test]
    fn a_still_stream_leaves_its_room_to_a_busy_one() {
        let seconds = run(&[BUSY, STILL], 20, |_| 100e6, |_| 0.02);
        assert!(mean(&seconds[5..], 0) > 85e6, "{seconds:?}");
    }

    #[test]
    fn a_link_that_recovers_is_used_in_full_again() {
        let dip = |time| {
            if (3.0..6.0).contains(&time) {
                60e6
            } else {
                1e9
            }
        };
        let seconds = run(&[BUSY], 25, dip, |_| 0.005);
        assert!(seconds[5].part < 0.35, "{seconds:?}");
        assert!(seconds[24].part == 1.0, "{seconds:?}");
    }

    #[test]
    fn no_stream_is_held_to_less_than_its_encoder_keeps_up_with() {
        for second in run(&[BUSY], 10, |_| 20e6, |_| 0.02) {
            assert!(second.part >= LEAST);
        }
    }

    #[test]
    fn a_queue_of_other_traffic_does_not_starve_the_video() {
        // It fills the network's queue from the third second on and never drains it.
        let trip = |time| if time < 3.0 { 0.01 } else { 0.09 };
        let seconds = run(&[BUSY], 20, |_| 1e9, trip);
        let cuts: usize = seconds.iter().map(|second| second.cuts).sum();
        assert!(cuts <= 1, "{seconds:?}");
        assert!(seconds[19].part == 1.0, "{seconds:?}");
    }

    #[test]
    fn a_delay_does_not_cut_a_still_picture() {
        let low = Stream { full: 5e6, ..STILL };
        // Something other than the video holds packets up for 0.4 s.
        let trip = |time| {
            if (3.0..3.4).contains(&time) {
                0.08
            } else {
                0.0005
            }
        };
        let seconds = run(&[low], 6, |_| 1e9, trip);
        assert!(seconds.iter().all(|second| second.cuts == 0), "{seconds:?}");
    }
}
