//! Every display the host has made: those of the running session, and with keeping on, those
//! kept from sessions that ended. Kept displays live while the host runs; their shapes are saved
//! so the host makes them again, with the same serial numbers, when it starts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex, MutexGuard, Weak};

use macstream_net::FrameSink;
use macstream_net::host::{Host, SessionClient};
use macstream_proto::control::{DisplayId, MAX_MADE_DISPLAYS, Slot, Target, VirtualMode};
use objc2_core_graphics::CGDirectDisplayID;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::display::{self, Display};
use super::made::{self, MadeDisplay};
use crate::control::KeepMadeDisplays;

/// The host's made displays, shared by the platform, each session and the menu.
#[derive(Clone)]
pub struct MadeDisplays {
    shared: Arc<Shared>,
}

struct Shared {
    /// Held across each make, so two never place their displays at once, and while kept
    /// displays are made again at start, so a session that starts then finds them.
    making: Mutex<()>,
    state: Mutex<State>,
    path: PathBuf,
    available: bool,
}

struct State {
    keep: bool,
    displays: Vec<Entry>,
    /// What each stream of the running session shows and how to stop it, for a display that
    /// goes unasked.
    streams: Vec<Watcher>,
    /// Saved displays not made again yet.
    saved: Vec<SavedDisplay>,
}

struct Entry {
    display: MadeDisplay,
    /// The running session made or showed it, so turning keeping off leaves it until the
    /// session ends.
    used: bool,
    /// Removed while the session shows it: it goes once the stream has moved off it.
    removing: bool,
}

impl Entry {
    fn is_there(&self) -> bool {
        !self.removing && !self.display.is_gone()
    }
}

struct Watcher {
    slot: Slot,
    shown: Arc<AtomicU32>,
    sink: FrameSink,
}

impl Watcher {
    fn shows(&self, id: CGDirectDisplayID) -> bool {
        self.shown.load(Ordering::Acquire) == id
    }
}

impl State {
    fn shown(&self, id: CGDirectDisplayID) -> impl Iterator<Item = &Watcher> {
        self.streams.iter().filter(move |stream| stream.shows(id))
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    keep: bool,
    displays: Vec<SavedDisplay>,
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedDisplay {
    mode: VirtualMode,
    serial: u32,
    name: String,
}

/// A made display as the menu lists it.
pub struct Listed {
    pub id: CGDirectDisplayID,
    pub name: String,
    pub mode: VirtualMode,
}

impl MadeDisplays {
    /// Reads whether to keep made displays, and those kept when the host last ran, from the
    /// host's data directory.
    pub fn load(data: &Path) -> Self {
        let path = data.join("made-displays.json");
        let saved: Saved = macstream_net::store::load(&path).unwrap_or_else(|error| {
            warn!(%error, "not keeping the displays made before");
            Saved::default()
        });
        Self {
            shared: Arc::new(Shared {
                making: Mutex::new(()),
                state: Mutex::new(State {
                    keep: saved.keep,
                    displays: Vec::new(),
                    streams: Vec::new(),
                    saved: if saved.keep {
                        saved.displays
                    } else {
                        Vec::new()
                    },
                }),
                path,
                available: made::available(),
            }),
        }
    }

    /// Whether this Mac can make displays at all.
    pub fn available(&self) -> bool {
        self.shared.available
    }

    /// Makes the kept displays again, on a thread of their own: each takes up to seconds. Returns
    /// once that thread holds `making`, so a session that starts after waits for them.
    pub fn restore(&self) {
        if !self.shared.available || self.shared.lock().saved.is_empty() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let holding = Arc::new(Barrier::new(2));
        let held = Arc::clone(&holding);
        let spawned = std::thread::Builder::new()
            .name("macstream-kept-displays".to_owned())
            .spawn(move || {
                let _making = shared.making();
                held.wait();
                shared.restore();
            });
        match spawned {
            Ok(_) => {
                holding.wait();
            }
            Err(error) => warn!(%error, "cannot make the kept displays again"),
        }
    }

    pub fn list(&self) -> Vec<Listed> {
        self.shared
            .lock()
            .displays
            .iter()
            .filter(|entry| entry.is_there())
            .map(|entry| Listed {
                id: entry.display.id,
                name: entry.display.name.clone(),
                mode: entry.display.mode,
            })
            .collect()
    }

    /// Removes the made displays `ids`. One a stream of the running session shows goes once
    /// every stream showing it has moved to the main display; when it is the main display, it
    /// goes now, as a lost one does.
    pub fn remove(&self, ids: &[CGDirectDisplayID]) {
        let mut state = self.shared.lock();
        let mut taken = Vec::new();
        for id in ids {
            let Some(at) = state
                .displays
                .iter()
                .position(|entry| entry.display.id == *id)
            else {
                continue;
            };
            let main = display::is_main(*id);
            let mut shown = false;
            for stream in state.shown(*id) {
                if main {
                    stream.sink.display_gone(DisplayId(*id));
                } else {
                    stream.sink.show_main();
                }
                shown = true;
            }
            if shown && !main {
                state.displays[at].removing = true;
            } else {
                taken.push(state.displays.remove(at).display);
            }
        }
        self.shared.save(&state);
        drop(state);
        drop_later(taken);
    }

    /// Starts holding displays for a session.
    pub fn begin(&self, client: SessionClient) -> SessionDisplays {
        SessionDisplays {
            shared: Arc::clone(&self.shared),
            client,
        }
    }

    /// Whether display `id` is one the host made that goes when the running session ends.
    pub fn goes_with_session(&self, id: CGDirectDisplayID) -> bool {
        made::is_made(id) && !self.shared.lock().keep
    }
}

impl KeepMadeDisplays for MadeDisplays {
    fn keeps(&self) -> bool {
        self.shared.lock().keep
    }

    fn set_keep(&self, host: &Host, keep: bool) -> Result<(), String> {
        if !self.shared.available {
            return Err("this Mac cannot make displays".to_owned());
        }
        let mut state = self.shared.lock();
        let was = std::mem::replace(&mut state.keep, keep);
        // Written before anything changes, so a setting shown as changed holds after a restart.
        if let Err(error) = self.shared.write(&state) {
            state.keep = was;
            return Err(format!("could not save the setting: {error}"));
        }
        let mut taken = Vec::new();
        if !keep {
            state.saved.clear();
            // A display shown may be a kept main display a stream found without asking.
            let shown: Vec<CGDirectDisplayID> = state
                .streams
                .iter()
                .map(|stream| stream.shown.load(Ordering::Acquire))
                .collect();
            let (used, unused): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut state.displays)
                .into_iter()
                .partition(|entry| entry.used || shown.contains(&entry.display.id));
            state.displays = used;
            taken = unused.into_iter().map(|entry| entry.display).collect();
        }
        drop(state);
        info!(keep, "keeping displays made for sessions");
        drop_later(taken);
        // Whether a display goes with the session changed.
        display::republish(host.clone(), self.clone());
        Ok(())
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn making(&self) -> MutexGuard<'_, ()> {
        self.making
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Writes whether to keep displays and, when keeping, every one there or not made again yet.
    fn save(&self, state: &State) {
        if let Err(error) = self.write(state) {
            warn!(%error, "could not save the made displays");
        }
    }

    fn write(&self, state: &State) -> Result<(), macstream_net::store::StoreError> {
        let displays = if state.keep {
            let made = state.displays.iter().filter(|entry| entry.is_there());
            made.map(|entry| SavedDisplay {
                mode: entry.display.mode,
                serial: entry.display.serial,
                name: entry.display.name.clone(),
            })
            .chain(state.saved.iter().cloned())
            .collect()
        } else {
            Vec::new()
        };
        let saved = Saved {
            keep: state.keep,
            displays,
        };
        macstream_net::store::save(&self.path, &saved)
    }

    /// Makes the saved displays again. The caller holds `making`.
    fn restore(self: &Arc<Self>) {
        loop {
            let next = {
                let mut state = self.lock();
                if !state.keep || state.saved.is_empty() {
                    break;
                }
                state.saved.remove(0)
            };
            let made =
                MadeDisplay::new(next.mode, next.serial, next.name.clone(), self.when_lost());
            let mut state = self.lock();
            if !state.keep {
                drop(state);
                drop(made);
                break;
            }
            match made {
                Ok(display) => state.displays.push(Entry {
                    display,
                    used: false,
                    removing: false,
                }),
                Err(error) => {
                    warn!(mode = %next.mode, %error, "could not make a kept display again")
                }
            }
            self.save(&state);
        }
    }

    /// Makes a display of `mode` for `client`, numbered after the client's others. The caller
    /// holds `making`.
    fn make(self: &Arc<Self>, mode: VirtualMode, client: &SessionClient) -> Result<Entry, String> {
        let (serial, name) = {
            let state = self.lock();
            let count = state
                .displays
                .iter()
                .filter(|entry| entry.is_there())
                .count();
            if count >= MAX_MADE_DISPLAYS {
                return Err(format!(
                    "the Mac already has {MAX_MADE_DISPLAYS} made displays, the most it may"
                ));
            }
            // From the client's fingerprint, so macOS keeps that client's settings for each, and
            // apart from every other made display's, as macOS needs of displays that exist
            // together.
            let fingerprint = client.fingerprint.0;
            let first = u32::from_le_bytes([
                fingerprint[0],
                fingerprint[1],
                fingerprint[2],
                fingerprint[3],
            ]);
            let taken = |serial| {
                state
                    .displays
                    .iter()
                    .any(|entry| entry.display.serial == serial)
            };
            let mut place = 0;
            while taken(first.wrapping_add(place)) {
                place += 1;
            }
            let name = match place {
                0 => format!("macstream for {}", client.name),
                _ => format!("macstream {} for {}", place + 1, client.name),
            };
            (first.wrapping_add(place), name)
        };
        let display = MadeDisplay::new(mode, serial, name, self.when_lost())?;
        Ok(Entry {
            display,
            used: true,
            removing: false,
        })
    }

    /// What to do when a made display goes without the host asking: stop each stream that shows
    /// it, and forget it.
    fn when_lost(self: &Arc<Self>) -> impl FnOnce(CGDirectDisplayID) + Send + 'static {
        let shared = Arc::downgrade(self);
        move |id| {
            let Some(shared) = Weak::upgrade(&shared) else {
                return;
            };
            let mut state = shared.lock();
            state
                .shown(id)
                .for_each(|stream| stream.sink.display_gone(DisplayId(id)));
            state.displays.retain(|entry| entry.display.id != id);
            shared.save(&state);
        }
    }
}

/// The running session's hold on the made displays. Dropping it ends the session's hold:
/// without keeping, its displays go then.
pub struct SessionDisplays {
    shared: Arc<Shared>,
    client: SessionClient,
}

impl SessionDisplays {
    /// Watches stream `slot`, which sends its frames to `sink` and shows the display in `shown`,
    /// until [`SessionDisplays::unwatch`].
    pub fn watch(&self, slot: Slot, shown: Arc<AtomicU32>, sink: FrameSink) {
        let mut state = self.shared.lock();
        state.streams.retain(|stream| stream.slot != slot);
        state.streams.push(Watcher { slot, shown, sink });
    }

    /// Stream `slot` has stopped, showing display `id`: one removed while shown goes now, unless
    /// another stream shows it.
    pub fn unwatch(&self, slot: Slot, id: CGDirectDisplayID) {
        self.shared
            .lock()
            .streams
            .retain(|stream| stream.slot != slot);
        self.left(id);
    }

    /// The displays for a request's `make`, in its order: kept ones of the same shape first,
    /// then made ones, one at a time, each placed right of every display there already.
    pub fn start(&self, make: &[VirtualMode]) -> Vec<Option<DisplayId>> {
        if make.is_empty() {
            return Vec::new();
        }
        let _making = self.shared.making();
        let ids = make
            .iter()
            .map(|&mode| {
                if let Some(kept) = self.reuse(|entry| !entry.used && entry.display.mode == mode) {
                    return Some(DisplayId(kept.id));
                }
                match self.shared.make(mode, &self.client) {
                    Ok(entry) => {
                        let id = entry.display.id;
                        self.shared.lock().displays.push(entry);
                        Some(DisplayId(id))
                    }
                    Err(error) => {
                        warn!(%mode, %error, "could not make a display for the session");
                        None
                    }
                }
            })
            .collect();
        self.shared.save(&self.shared.lock());
        ids
    }

    /// The display `target` names. A made display in the shape asked for is shown again while
    /// it is there; otherwise one is made.
    pub fn resolve(&self, target: Target) -> Result<Display, String> {
        match target {
            Target::Display(DisplayId(id)) => match self.reuse(|entry| entry.display.id == id) {
                Some(made) => Ok(made),
                None => display::find(Some(DisplayId(id))),
            },
            Target::Virtual(mode) => {
                let _making = self.shared.making();
                if let Some(made) = self.reuse(|entry| entry.display.mode == mode) {
                    return Ok(made);
                }
                let entry = self.shared.make(mode, &self.client)?;
                let display = entry.display.display();
                let mut state = self.shared.lock();
                state.displays.push(entry);
                self.shared.save(&state);
                Ok(display)
            }
        }
    }

    /// Marks the first made display there that `wanted` picks as the session's, and returns it
    /// sized by its shape, which macOS may not report yet.
    fn reuse(&self, wanted: impl Fn(&Entry) -> bool) -> Option<Display> {
        let mut state = self.shared.lock();
        let entry = state
            .displays
            .iter_mut()
            .find(|entry| entry.is_there() && wanted(entry))?;
        entry.used = true;
        Some(entry.display.display())
    }

    /// A stream has moved off display `id`: one removed while shown goes now, unless another
    /// stream shows it.
    pub fn left(&self, id: CGDirectDisplayID) {
        let mut state = self.shared.lock();
        if state.shown(id).next().is_some() {
            return;
        }
        let Some(at) = state
            .displays
            .iter()
            .position(|entry| entry.display.id == id && entry.removing)
        else {
            return;
        };
        let gone = state.displays.remove(at);
        drop(state);
        drop(gone);
    }
}

impl Drop for SessionDisplays {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.streams.clear();
        let keep = state.keep;
        let (stay, go): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut state.displays)
            .into_iter()
            .partition(|entry| keep && !entry.removing);
        state.displays = stay;
        for entry in &mut state.displays {
            entry.used = false;
        }
        self.shared.save(&state);
        drop(state);
        // Here rather than on a thread, so they are gone before the next session starts.
        drop(go);
    }
}

/// Drops `displays` on a thread: each waits up to a second for its process to exit.
fn drop_later(displays: Vec<MadeDisplay>) {
    if displays.is_empty() {
        return;
    }
    // A thread that cannot start drops them here instead, along with the closure.
    let _ = std::thread::Builder::new()
        .name("macstream-remove-displays".to_owned())
        .spawn(move || drop(displays));
}
