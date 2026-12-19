//! The streams a session's windows hold: which slots are taken and what each shows, so every
//! window's menu offers only the displays no window shows yet.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use deskstream_proto::control::{DisplayId, MAX_STREAMS, Slot, StreamInfo};
use tokio::sync::watch;

pub struct Windows {
    slots: Mutex<BTreeMap<Slot, Held>>,
}

/// What a taken slot holds.
enum Held {
    /// The display asked for, while the host opens its stream.
    Opening(DisplayId),
    Open(watch::Receiver<StreamInfo>),
}

impl Held {
    fn display(&self) -> DisplayId {
        match self {
            Self::Opening(display) => *display,
            Self::Open(info) => info.borrow().display,
        }
    }
}

impl Windows {
    /// The session's window alone, showing stream 0.
    pub fn new(first: watch::Receiver<StreamInfo>) -> Self {
        Self {
            slots: Mutex::new(BTreeMap::from([(0, Held::Open(first))])),
        }
    }

    /// Takes the first free slot for a window about to open on `display`, or None when every
    /// one is taken.
    pub fn reserve(&self, display: DisplayId) -> Option<Slot> {
        let mut slots = self.slots();
        let free = (0..MAX_STREAMS as Slot).find(|slot| !slots.contains_key(slot))?;
        slots.insert(free, Held::Opening(display));
        Some(free)
    }

    /// Stream `slot`, reserved before, opened and shows what `info` says.
    pub fn opened(&self, slot: Slot, info: watch::Receiver<StreamInfo>) {
        self.slots().insert(slot, Held::Open(info));
    }

    /// Frees `slot`, whose window closed or did not open.
    pub fn release(&self, slot: Slot) {
        self.slots().remove(&slot);
    }

    /// Whether another window may open.
    pub fn room(&self) -> bool {
        self.slots().len() < MAX_STREAMS
    }

    /// The displays the windows show or are opening on.
    pub fn shown(&self) -> Vec<DisplayId> {
        self.slots().values().map(Held::display).collect()
    }

    /// The displays the windows other than stream `slot`'s show or are opening on.
    pub fn shown_by_others(&self, slot: Slot) -> Vec<DisplayId> {
        self.slots()
            .iter()
            .filter(|&(&other, _)| other != slot)
            .map(|(_, held)| held.display())
            .collect()
    }

    fn slots(&self) -> MutexGuard<'_, BTreeMap<Slot, Held>> {
        // Plain data, still whole after a panic elsewhere.
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use deskstream_proto::control::VideoFormat;

    use super::*;

    fn showing(display: u32) -> watch::Receiver<StreamInfo> {
        watch::channel(StreamInfo {
            format: VideoFormat::HevcMain,
            width: 1920,
            height: 1080,
            fps: 60,
            display: DisplayId(display),
            bitrate: 20_000_000,
        })
        .1
    }

    #[test]
    fn slots_are_taken_in_order_and_freed_for_the_next_window() {
        let windows = Windows::new(showing(1));
        assert_eq!(windows.reserve(DisplayId(7)), Some(1));
        assert_eq!(windows.reserve(DisplayId(8)), Some(2));
        assert_eq!(windows.shown(), [DisplayId(1), DisplayId(7), DisplayId(8)]);
        windows.opened(1, showing(9));
        assert_eq!(windows.shown(), [DisplayId(1), DisplayId(9), DisplayId(8)]);
        assert_eq!(windows.shown_by_others(1), [DisplayId(1), DisplayId(8)]);
        assert!(windows.room());
        assert_eq!(windows.reserve(DisplayId(10)), Some(3));
        assert!(!windows.room());
        assert_eq!(windows.reserve(DisplayId(11)), None);
        windows.release(1);
        assert_eq!(windows.shown(), [DisplayId(1), DisplayId(8), DisplayId(10)]);
        assert_eq!(windows.reserve(DisplayId(12)), Some(1));
    }
}
