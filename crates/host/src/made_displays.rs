//! Every display the host has made: those of the running session, and with keeping on, those
//! kept from sessions that ended. Kept displays live while the host runs; their shapes are saved
//! so the host makes them again, with the same serial numbers, when it starts.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex, MutexGuard, Weak};

use deskstream_net::host::SessionClient;
use deskstream_net::identity::Fingerprint;
use deskstream_proto::control::{DisplayId, MAX_MADE_DISPLAYS, Slot, Target, VirtualMode};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::control::KeepMadeDisplays;

#[derive(Clone, Copy, Debug)]
pub struct Display {
    pub id: u32,
    /// The backing size in pixels, twice the points on a Retina display.
    pub pixels: (u32, u32),
    pub refresh_hz: f64,
}

pub(crate) type Lost = Box<dyn FnOnce(u32) + Send>;

pub(crate) trait Publisher: Send + Sync {
    fn republish(&self);
}

pub(crate) trait Adapter: Send + Sync {
    fn make(
        &self,
        mode: VirtualMode,
        serial: u32,
        name: String,
        lost: Lost,
    ) -> Result<Box<dyn HeldDisplay>, String>;
    fn is_main(&self, id: u32) -> bool;
    fn is_made(&self, id: u32) -> bool;
    fn is_made_with(&self, id: u32, serial: u32) -> bool;
    fn find(&self, id: DisplayId) -> Result<Display, String>;
    fn save(&self, saved: &Saved) -> Result<(), String>;
}

/// Dropping this handle releases the display. Its size and rate come from the requested mode
/// because a newly placed display may not report them yet.
pub(crate) trait HeldDisplay: Send {
    fn display(&self) -> Display;
    fn mode(&self) -> VirtualMode;
    fn serial(&self) -> u32;
    fn name(&self) -> &str;
    fn is_gone(&self) -> bool;
}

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
    adapter: Box<dyn Adapter>,
    available: bool,
}

struct State {
    keep: bool,
    // The publisher owns the host, which owns this manager through its platform.
    publisher: Option<Weak<dyn Publisher>>,
    displays: Vec<Entry>,
    /// What each stream of the running session shows and how to stop it, for a display that
    /// goes unasked.
    streams: Vec<Watcher>,
    /// Saved displays not made again yet.
    saved: Vec<SavedDisplay>,
    /// The serial and client of the display being made, which macOS lists before it is in
    /// `displays`.
    coming: Option<(u32, Option<Fingerprint>)>,
}

struct Entry {
    held: Box<dyn HeldDisplay>,
    /// The client it was made for, which may remove it; None for one kept from before the host
    /// recorded that.
    client: Option<Fingerprint>,
    /// The running session made or showed it, so turning keeping off leaves it until the
    /// session ends.
    used: bool,
    /// Given to the running session for one of the shapes its hello listed, so another of the
    /// same shape gets a display of its own.
    given: bool,
    /// Removed while the session shows it: it goes once the stream has moved off it.
    removing: bool,
}

impl Entry {
    fn id(&self) -> u32 {
        self.held.display().id
    }

    fn is_there(&self) -> bool {
        !self.removing && !self.held.is_gone()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StreamRequest {
    ShowMain,
    DisplayGone(DisplayId),
}

struct Watcher {
    slot: Slot,
    shown: Arc<AtomicU32>,
    notify: Box<dyn Fn(StreamRequest) + Send>,
}

impl Watcher {
    fn shows(&self, id: u32) -> bool {
        self.shown.load(Ordering::Acquire) == id
    }
}

impl State {
    fn shown(&self, id: u32) -> impl Iterator<Item = &Watcher> {
        self.streams.iter().filter(move |stream| stream.shows(id))
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Saved {
    keep: bool,
    displays: Vec<SavedDisplay>,
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedDisplay {
    mode: VirtualMode,
    serial: u32,
    name: String,
    #[serde(default)]
    client: Option<Fingerprint>,
}

/// A made display as the menu lists it.
pub struct Listed {
    pub id: u32,
    pub name: String,
    pub mode: VirtualMode,
}

impl MadeDisplays {
    pub(crate) fn new(adapter: impl Adapter + 'static, available: bool, saved: Saved) -> Self {
        Self {
            shared: Arc::new(Shared {
                making: Mutex::new(()),
                state: Mutex::new(State {
                    keep: saved.keep,
                    publisher: None,
                    displays: Vec::new(),
                    streams: Vec::new(),
                    coming: None,
                    saved: if saved.keep {
                        saved.displays
                    } else {
                        Vec::new()
                    },
                }),
                adapter: Box::new(adapter),
                available,
            }),
        }
    }

    pub(crate) fn set_publisher(&self, publisher: Weak<dyn Publisher>) {
        self.shared.lock().publisher = Some(publisher);
    }

    /// Whether this host can make displays at all.
    pub fn available(&self) -> bool {
        self.shared.available
    }

    /// Makes the kept displays again, on a thread of their own: each takes up to seconds. Returns
    /// once that thread holds `making`, so a session that starts after waits for them.
    pub fn restore(&self) {
        if !self.available() || self.shared.lock().saved.is_empty() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let holding = Arc::new(Barrier::new(2));
        let held = Arc::clone(&holding);
        let spawned = std::thread::Builder::new()
            .name("deskstream-kept-displays".to_owned())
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
                id: entry.id(),
                name: entry.held.name().to_owned(),
                mode: entry.held.mode(),
            })
            .collect()
    }

    /// Closes every live virtual display helper without erasing saved kept displays.
    pub fn shutdown(&self) {
        self.shared.lock().displays.clear();
    }

    /// Removes the made displays `ids`, as [`Shared::remove`] does.
    pub fn remove(&self, ids: &[u32]) {
        self.shared.remove(ids);
    }

    /// Starts holding displays for a session that opens on `show`.
    pub fn begin(&self, client: SessionClient, show: Option<Target>) -> SessionDisplays {
        SessionDisplays {
            shared: Arc::clone(&self.shared),
            client,
            show,
        }
    }

    /// Whether display `id` is one the host made that goes when the running session ends.
    pub fn goes_with_session(&self, id: u32) -> bool {
        self.shared.adapter.is_made(id) && !self.shared.lock().keep
    }
}

impl KeepMadeDisplays for MadeDisplays {
    fn keeps(&self) -> bool {
        self.shared.lock().keep
    }

    fn set_keep(&self, keep: bool) -> Result<(), String> {
        if !self.available() {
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
            let shown: Vec<u32> = state
                .streams
                .iter()
                .map(|stream| stream.shown.load(Ordering::Acquire))
                .collect();
            let (used, unused): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut state.displays)
                .into_iter()
                .partition(|entry| entry.used || shown.contains(&entry.id()));
            state.displays = used;
            taken = unused.into_iter().map(|entry| entry.held).collect();
        }
        let publisher = state.publisher.as_ref().and_then(Weak::upgrade);
        drop(state);
        info!(keep, "keeping displays made for sessions");
        drop_later(taken);
        // Whether a display goes with the session changed.
        if let Some(publisher) = publisher {
            publisher.republish();
        }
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

    /// Removes the made displays `ids`. Stream 0 showing one moves to the main display, and
    /// another stream showing it closes; it goes once no stream shows it. A display that is the
    /// main one goes now, as a lost one does, and stream 0 moves off it the same way.
    fn remove(&self, ids: &[u32]) {
        let mut state = self.lock();
        let mut taken = Vec::new();
        for id in ids {
            let Some(at) = state.displays.iter().position(|entry| entry.id() == *id) else {
                continue;
            };
            let main = self.adapter.is_main(*id);
            let mut shown = false;
            for stream in state.shown(*id) {
                if main || stream.slot != 0 {
                    (stream.notify)(StreamRequest::DisplayGone(DisplayId(*id)));
                } else {
                    (stream.notify)(StreamRequest::ShowMain);
                }
                shown = true;
            }
            if shown && !main {
                state.displays[at].removing = true;
            } else {
                taken.push(state.displays.remove(at).held);
            }
        }
        self.save(&state);
        drop(state);
        drop_later(taken);
    }

    /// Writes whether to keep displays and, when keeping, every one there or not made again yet.
    fn save(&self, state: &State) {
        if let Err(error) = self.write(state) {
            warn!(%error, "could not save the made displays");
        }
    }

    fn write(&self, state: &State) -> Result<(), String> {
        let displays = if state.keep {
            let made = state.displays.iter().filter(|entry| entry.is_there());
            made.map(|entry| SavedDisplay {
                mode: entry.held.mode(),
                serial: entry.held.serial(),
                name: entry.held.name().to_owned(),
                client: entry.client,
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
        self.adapter.save(&saved)
    }

    /// Makes the saved displays again. The caller holds `making`.
    fn restore(self: &Arc<Self>) {
        loop {
            let next = {
                let mut state = self.lock();
                if !state.keep || state.saved.is_empty() {
                    break;
                }
                let next = state.saved.remove(0);
                state.coming = Some((next.serial, next.client));
                next
            };
            let made = self
                .adapter
                .make(next.mode, next.serial, next.name, self.when_lost());
            let mut state = self.lock();
            state.coming = None;
            if !state.keep {
                drop(state);
                drop(made);
                break;
            }
            match made {
                Ok(display) => state.displays.push(Entry {
                    held: display,
                    client: next.client,
                    used: false,
                    given: false,
                    removing: false,
                }),
                Err(error) => {
                    warn!(mode = %next.mode, %error, "could not make a kept display again")
                }
            }
            self.save(&state);
        }
    }

    /// Makes and adds a display of `mode` for `client`, numbered after the client's others. The
    /// caller holds `making`.
    fn make(
        self: &Arc<Self>,
        mode: VirtualMode,
        client: &SessionClient,
    ) -> Result<Display, String> {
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
                    .any(|entry| entry.held.serial() == serial)
            };
            let mut place = 0;
            while taken(first.wrapping_add(place)) {
                place += 1;
            }
            let name = match place {
                0 => format!("DeskStream for {}", client.name),
                _ => format!("DeskStream {} for {}", place + 1, client.name),
            };
            (first.wrapping_add(place), name)
        };
        self.make_as(mode, serial, name, client, true)
    }

    /// Makes and adds a display of `mode` for `client` with a serial number no other made display
    /// has, `used` by the running session or not. The caller holds `making`.
    fn make_as(
        self: &Arc<Self>,
        mode: VirtualMode,
        serial: u32,
        name: String,
        client: &SessionClient,
        used: bool,
    ) -> Result<Display, String> {
        self.lock().coming = Some((serial, Some(client.fingerprint)));
        let made = self.adapter.make(mode, serial, name, self.when_lost());
        let mut state = self.lock();
        state.coming = None;
        let display = made?;
        let shown = display.display();
        state.displays.push(Entry {
            held: display,
            client: Some(client.fingerprint),
            used,
            given: false,
            removing: false,
        });
        Ok(shown)
    }

    /// What to do when a made display goes without the host asking: stop each stream that shows
    /// it, and forget it.
    fn when_lost(self: &Arc<Self>) -> Lost {
        let shared = Arc::downgrade(self);
        Box::new(move |id| {
            let Some(shared) = Weak::upgrade(&shared) else {
                return;
            };
            let mut state = shared.lock();
            state
                .shown(id)
                .for_each(|stream| (stream.notify)(StreamRequest::DisplayGone(DisplayId(id))));
            state.displays.retain(|entry| entry.id() != id);
            shared.save(&state);
        })
    }
}

/// The running session's hold on the made displays. Dropping it ends the session's hold:
/// without keeping, its displays go then.
pub struct SessionDisplays {
    shared: Arc<Shared>,
    client: SessionClient,
    /// What the session's hello said to open on.
    show: Option<Target>,
}

impl SessionDisplays {
    /// Watches stream `slot`, which shows the display in `shown`,
    /// until [`SessionDisplays::unwatch`].
    pub(crate) fn watch(
        &self,
        slot: Slot,
        shown: Arc<AtomicU32>,
        notify: impl Fn(StreamRequest) + Send + 'static,
    ) {
        let mut state = self.shared.lock();
        state.streams.retain(|stream| stream.slot != slot);
        state.streams.push(Watcher {
            slot,
            shown,
            notify: Box::new(notify),
        });
    }

    /// Stream `slot` has stopped, showing display `id`: one removed while shown goes now, unless
    /// another stream shows it.
    pub fn unwatch(&self, slot: Slot, id: u32) {
        self.shared
            .lock()
            .streams
            .retain(|stream| stream.slot != slot);
        self.left(id);
    }

    /// The display for the next shape the session's hello listed: one there already, kept or
    /// made since for a stream that asked for the shape, else a new one, placed right of every
    /// display there. None is given twice. A new one takes the place of one kept for the client
    /// that the session has no use for, so changing the shapes in Settings does not add displays
    /// to those kept from before. `later` are the shapes listed after this one.
    pub fn give(&self, mode: VirtualMode, later: &[VirtualMode]) -> Result<DisplayId, String> {
        let _making = self.shared.making();
        let kept = self.next_to_give(&self.shared.lock(), mode);
        let display = match kept.and_then(|id| self.reuse(id)) {
            Some(display) => display,
            None => self.make_or_replace(mode, later)?,
        };
        let mut state = self.shared.lock();
        // Gone already when its process exited meanwhile, which the streams showing it hear.
        if let Some(entry) = state
            .displays
            .iter_mut()
            .find(|entry| entry.id() == display.id)
        {
            entry.given = true;
        }
        self.shared.save(&state);
        Ok(DisplayId(display.id))
    }

    /// Makes a display of `mode`, in place of one the session has no use for when there is one.
    /// The caller holds `making`.
    fn make_or_replace(&self, mode: VirtualMode, later: &[VirtualMode]) -> Result<Display, String> {
        let mut state = self.shared.lock();
        let unwanted = self.unwanted(&state, later);
        let main = |at: &usize| self.shared.adapter.is_main(state.displays[*at].id());
        // The Mac's main display can be the only one, as with the lid closed, so it goes last and
        // only once the new one is there, which then has a number of its own.
        let Some(at) = unwanted.iter().copied().find(|at| !main(at)) else {
            let old = unwanted.first().map(|at| state.displays[*at].id());
            drop(state);
            let display = self.shared.make(mode, &self.client)?;
            if let Some(old) = old {
                self.release_unused(old);
            }
            return Ok(display);
        };
        // Taken out in the same step as it was chosen, before a stream can ask for it, and gone
        // before the new one has its number and name.
        let old = state.displays.remove(at).held;
        drop(state);
        let (was, serial, name) = (old.mode(), old.serial(), old.name().to_owned());
        info!(display = old.display().id, %was, %mode, "replacing a kept display");
        drop(old);
        self.shared
            .make_as(mode, serial, name.clone(), &self.client, true)
            .inspect_err(|_| {
                // Unused, so a later shape can take its place.
                let again = self.shared.make_as(was, serial, name, &self.client, false);
                if let Err(error) = again {
                    warn!(mode = %was, %error, "could not make the replaced display again");
                }
                self.shared.save(&self.shared.lock());
            })
    }

    /// Where the displays are that were kept for the session's client and that nothing in the
    /// session has used, or will for what it opens on or the shapes `later`.
    fn unwanted(&self, state: &State, later: &[VirtualMode]) -> Vec<usize> {
        let mut needed = later.to_vec();
        match self.show {
            Some(Target::Virtual(mode))
                if !needed.contains(&mode)
                    && !state
                        .displays
                        .iter()
                        .any(|entry| entry.used && entry.held.mode() == mode) =>
            {
                needed.push(mode);
            }
            _ => {}
        }
        let mut unwanted = Vec::new();
        for at in self.for_giving(state) {
            let entry = &state.displays[at];
            match needed.iter().position(|shape| *shape == entry.held.mode()) {
                Some(met) => {
                    needed.swap_remove(met);
                }
                None if self.is_replaceable(state, entry) => unwanted.push(at),
                None => {}
            }
        }
        unwanted
    }

    /// Where the displays are that the session was not given yet, in the order it gets those of one
    /// shape: the client's that have to stay, then its main one, the hardest to replace, then its
    /// others, and another client's last.
    fn for_giving(&self, state: &State) -> impl Iterator<Item = usize> {
        let mut there: Vec<usize> = (0..state.displays.len())
            .filter(|at| state.displays[*at].is_there() && !state.displays[*at].given)
            .collect();
        there.sort_by_key(|at| {
            let entry = &state.displays[*at];
            (
                entry.client != Some(self.client.fingerprint),
                self.is_replaceable(state, entry),
                !self.shared.adapter.is_main(entry.id()),
            )
        });
        there.into_iter()
    }

    /// The display of `mode` the session gets next, if one is there that it was not given yet.
    fn next_to_give(&self, state: &State, mode: VirtualMode) -> Option<u32> {
        self.for_giving(state)
            .map(|at| &state.displays[at])
            .find(|entry| entry.held.mode() == mode)
            .map(Entry::id)
    }

    /// The display to show for `mode`: one the session has already, so showing a shape it was
    /// given takes up no second display, else the one it would get next.
    fn to_show(&self, state: &State, mode: VirtualMode) -> Option<u32> {
        state
            .displays
            .iter()
            .find(|entry| entry.is_there() && entry.used && entry.held.mode() == mode)
            .map(Entry::id)
            .or_else(|| self.next_to_give(state, mode))
    }

    /// Whether `entry` was kept for the session's client and nothing in the session shows or
    /// used it.
    fn is_replaceable(&self, state: &State, entry: &Entry) -> bool {
        !entry.used
            && entry.client == Some(self.client.fingerprint)
            && self.show != Some(Target::Display(DisplayId(entry.id())))
            && state.shown(entry.id()).next().is_none()
    }

    /// Lets display `id` go unless a stream has asked for it meanwhile.
    fn release_unused(&self, id: u32) {
        let mut state = self.shared.lock();
        let shown = state.shown(id).next().is_some();
        let at = state
            .displays
            .iter()
            .position(|entry| entry.id() == id && !entry.used && !shown);
        let old = at.map(|at| state.displays.remove(at));
        drop(state);
        drop(old);
    }

    /// The display `target` names. A made display in the shape asked for is shown again while
    /// it is there; otherwise one is made.
    pub fn resolve(&self, target: Target) -> Result<Display, String> {
        match target {
            Target::Display(DisplayId(id)) => match self.reuse(id) {
                Some(made) => Ok(made),
                None => self.shared.adapter.find(DisplayId(id)),
            },
            Target::Virtual(mode) => {
                let _making = self.shared.making();
                let there = self.to_show(&self.shared.lock(), mode);
                if let Some(made) = there.and_then(|id| self.reuse(id)) {
                    return Ok(made);
                }
                let display = self.shared.make(mode, &self.client)?;
                self.shared.save(&self.shared.lock());
                Ok(display)
            }
        }
    }

    /// Marks made display `id` as the session's while it is there, and returns it sized by its
    /// shape, which macOS may not report yet.
    fn reuse(&self, id: u32) -> Option<Display> {
        let mut state = self.shared.lock();
        let entry = state
            .displays
            .iter_mut()
            .find(|entry| entry.id() == id && entry.is_there())?;
        entry.used = true;
        Some(entry.held.display())
    }

    /// Whether display `id` is one made for this session's client, now or kept from before, or
    /// being made for it.
    pub fn yours(&self, id: u32) -> bool {
        let state = self.shared.lock();
        let client = Some(self.client.fingerprint);
        self.owns(&state, id)
            || state.coming.is_some_and(|(serial, made_for)| {
                made_for == client && self.shared.adapter.is_made_with(id, serial)
            })
    }

    fn owns(&self, state: &State, id: u32) -> bool {
        state.displays.iter().any(|entry| {
            entry.id() == id && entry.is_there() && entry.client == Some(self.client.fingerprint)
        })
    }

    /// Removes display `id` for the session's client, as [`Shared::remove`] does, or says why
    /// not.
    pub fn remove(&self, id: u32) -> Result<(), String> {
        if !self.owns(&self.shared.lock(), id) {
            return Err(format!("display {id} was not made for this device"));
        }
        info!(display = id, client = %self.client.name, "the client removed a made display");
        self.shared.remove(&[id]);
        Ok(())
    }

    /// A stream has moved off display `id`: one removed while shown goes now, unless another
    /// stream shows it.
    pub fn left(&self, id: u32) {
        let mut state = self.shared.lock();
        if state.shown(id).next().is_some() {
            return;
        }
        let Some(at) = state
            .displays
            .iter()
            .position(|entry| entry.id() == id && entry.removing)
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
            entry.given = false;
        }
        self.shared.save(&state);
        drop(state);
        // Here rather than on a thread, so they are gone before the next session starts.
        drop(go);
    }
}

/// Drops `displays` on a thread: each waits up to a second for its process to exit.
fn drop_later(displays: Vec<Box<dyn HeldDisplay>>) {
    if displays.is_empty() {
        return;
    }
    // A thread that cannot start drops them here instead, along with the closure.
    let _ = std::thread::Builder::new()
        .name("deskstream-remove-displays".to_owned())
        .spawn(move || drop(displays));
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::Duration;

    use super::*;

    const MODE: VirtualMode = VirtualMode {
        width: 1280,
        height: 720,
        refresh_hz: 120,
        hidpi: true,
    };
    const OTHER: VirtualMode = VirtualMode {
        width: 1440,
        ..MODE
    };
    const WIDE: VirtualMode = VirtualMode {
        width: 1920,
        ..MODE
    };
    const WAIT: Duration = Duration::from_secs(5);

    fn client() -> SessionClient {
        let mut fingerprint = [0; 32];
        fingerprint[..4].copy_from_slice(&[1, 2, 3, 4]);
        SessionClient {
            name: "PC".into(),
            fingerprint: Fingerprint(fingerprint),
        }
    }

    #[derive(Default)]
    struct Fake {
        next: AtomicU32,
        main: AtomicU32,
        live: Mutex<HashMap<u32, (u32, Lost)>>,
        saved: Mutex<Saved>,
        fail_save: AtomicBool,
        /// A shape macOS would not make.
        refused: Mutex<Option<VirtualMode>>,
        pause: Mutex<Option<(Sender<u32>, Receiver<()>)>>,
        dropped: Mutex<Option<Sender<u32>>>,
    }

    impl Fake {
        fn host(self: &Arc<Self>) -> MadeDisplays {
            MadeDisplays::new(self.clone(), true, self.saved.lock().unwrap().clone())
        }

        // Pause after the OS lists a display but before the manager gets its handle.
        fn pause_creation(&self) -> (Receiver<u32>, Sender<()>) {
            let (started, display) = mpsc::channel();
            let (resume, resumed) = mpsc::channel();
            *self.pause.lock().unwrap() = Some((started, resumed));
            (display, resume)
        }

        fn drops(&self) -> Receiver<u32> {
            let (send, receive) = mpsc::channel();
            *self.dropped.lock().unwrap() = Some(send);
            receive
        }

        fn lose(&self, id: u32) {
            let (_, lost) = self.live.lock().unwrap().remove(&id).unwrap();
            lost(id);
        }
    }

    struct Screen {
        os: Arc<Fake>,
        id: u32,
        mode: VirtualMode,
        serial: u32,
        name: String,
    }

    impl HeldDisplay for Screen {
        fn display(&self) -> Display {
            Display {
                id: self.id,
                pixels: self.mode.pixels(),
                refresh_hz: f64::from(self.mode.refresh_hz),
            }
        }

        fn mode(&self) -> VirtualMode {
            self.mode
        }
        fn serial(&self) -> u32 {
            self.serial
        }
        fn name(&self) -> &str {
            &self.name
        }
        fn is_gone(&self) -> bool {
            !self.os.is_made(self.id)
        }
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            self.os.live.lock().unwrap().remove(&self.id);
            if let Some(send) = self.os.dropped.lock().unwrap().as_ref() {
                // The test can stop listening before the session drops its remaining screens.
                let _ = send.send(self.id);
            }
        }
    }

    impl Adapter for Arc<Fake> {
        fn make(
            &self,
            mode: VirtualMode,
            serial: u32,
            name: String,
            lost: Lost,
        ) -> Result<Box<dyn HeldDisplay>, String> {
            if *self.refused.lock().unwrap() == Some(mode) {
                return Err("refused".into());
            }
            let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
            self.live.lock().unwrap().insert(id, (serial, lost));
            let pause = self.pause.lock().unwrap().take();
            if let Some((started, resume)) = pause {
                started.send(id).unwrap();
                resume.recv_timeout(WAIT).unwrap();
            }
            Ok(Box::new(Screen {
                os: self.clone(),
                id,
                mode,
                serial,
                name,
            }))
        }

        fn is_main(&self, id: u32) -> bool {
            self.main.load(Ordering::Relaxed) == id
        }

        fn is_made(&self, id: u32) -> bool {
            self.live.lock().unwrap().contains_key(&id)
        }

        fn is_made_with(&self, id: u32, serial: u32) -> bool {
            self.live
                .lock()
                .unwrap()
                .get(&id)
                .is_some_and(|(actual, _)| *actual == serial)
        }

        fn find(&self, id: DisplayId) -> Result<Display, String> {
            Err(format!("unknown display {}", id.0))
        }

        fn save(&self, saved: &Saved) -> Result<(), String> {
            if self.fail_save.load(Ordering::Relaxed) {
                return Err("disk full".into());
            }
            *self.saved.lock().unwrap() = saved.clone();
            Ok(())
        }
    }

    /// The displays for a hello listing `make`, as the host asks for them.
    fn give(session: &SessionDisplays, make: &[VirtualMode]) -> Vec<Option<DisplayId>> {
        make.iter()
            .enumerate()
            .map(|(at, &mode)| session.give(mode, &make[at + 1..]).ok())
            .collect()
    }

    fn watch(
        session: &SessionDisplays,
        slot: Slot,
        id: u32,
    ) -> (Arc<AtomicU32>, Receiver<StreamRequest>) {
        let shown = Arc::new(AtomicU32::new(id));
        let (send, receive) = mpsc::channel();
        session.watch(slot, shown.clone(), move |request| {
            send.send(request).unwrap()
        });
        (shown, receive)
    }

    #[test]
    fn kept_displays_count_towards_eight_but_can_be_reused_at_capacity() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        made.set_keep(true).unwrap();
        let ids = give(&made.begin(client(), None), &[MODE; 7]);
        assert!(ids.iter().all(Option::is_some));
        // Of another client's displays it replaces none.
        let mut other = client();
        other.fingerprint.0[31] = 1;
        let session = made.begin(other, None);
        assert_eq!(
            give(&session, &[MODE, OTHER, OTHER]),
            [ids[0], Some(DisplayId(8)), None]
        );
        assert!(
            session
                .resolve(Target::Virtual(VirtualMode {
                    refresh_hz: 60,
                    ..MODE
                }))
                .is_err()
        );
        let screen = session.resolve(Target::Virtual(MODE)).unwrap();
        assert_eq!(
            (screen.id, screen.pixels, screen.refresh_hz),
            (1, (2560, 1440), 120.0)
        );
        assert_eq!(os.next.load(Ordering::Relaxed), 8);
        assert_eq!(os.saved.lock().unwrap().displays.len(), 8);
    }

    /// A session of the client's that asks for `make`, and what it was given.
    fn session(made: &MadeDisplays, make: &[VirtualMode]) -> (SessionDisplays, Vec<u32>) {
        let session = made.begin(client(), None);
        let ids = give(&session, make);
        (session, ids.into_iter().map(|id| id.unwrap().0).collect())
    }

    fn listed(made: &MadeDisplays) -> Vec<(u32, VirtualMode)> {
        made.list().iter().map(|d| (d.id, d.mode)).collect()
    }

    #[test]
    fn a_session_with_new_shapes_replaces_the_displays_kept_for_its_client() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        made.set_keep(true).unwrap();
        assert_eq!(session(&made, &[MODE, MODE]).1, [1, 2]);
        assert_eq!(session(&made, &[OTHER, OTHER]).1, [3, 4]);
        assert_eq!(listed(&made), [(3, OTHER), (4, OTHER)]);
        assert!(os.is_made_with(3, 0x04030201) && os.is_made_with(4, 0x04030202));
        assert_eq!(made.list()[1].name, "DeskStream 2 for PC");
        assert_eq!(os.saved.lock().unwrap().displays.len(), 2);
        assert_eq!(
            session(&made, &[MODE, OTHER]).1,
            [5, 3],
            "one of the two is left for the shape that comes next"
        );
        assert_eq!(session(&made, &[OTHER]).1, [3]);
        assert_eq!(
            listed(&made),
            [(3, OTHER), (5, MODE)],
            "asking for fewer removes none"
        );
    }

    #[test]
    fn a_new_shape_replaces_no_display_in_use_or_of_another_client() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        made.set_keep(true).unwrap();
        let mut other = client();
        other.fingerprint.0[31] = 1;
        give(&made.begin(other, None), &[MODE]);
        session(&made, &[MODE, OTHER]);
        assert_eq!(listed(&made), [(1, MODE), (2, OTHER)]);
        drop(session(&made, &[MODE, MODE, OTHER]));
        assert_eq!(listed(&made), [(1, MODE), (2, OTHER), (3, MODE)]);
        // A window shows one, and the session opens on the other.
        let session = made.begin(client(), Some(Target::Display(DisplayId(3))));
        watch(&session, 1, 2);
        session.give(WIDE, &[]).unwrap();
        assert_eq!(listed(&made), [(1, MODE), (2, OTHER), (3, MODE), (4, WIDE)]);
    }

    #[test]
    fn a_shape_the_session_opens_on_needs_one_display_of_those_alike() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        made.set_keep(true).unwrap();
        session(&made, &[MODE, MODE]);
        os.main.store(2, Ordering::Relaxed);
        let session = made.begin(client(), Some(Target::Virtual(MODE)));
        assert_eq!(session.give(MODE, &[OTHER]), Ok(DisplayId(2)));
        // Stream 0 opens before the shapes after its own are made.
        assert_eq!(session.resolve(Target::Virtual(MODE)).unwrap().id, 2);
        assert_eq!(session.give(OTHER, &[]), Ok(DisplayId(3)));
        assert_eq!(listed(&made), [(2, MODE), (3, OTHER)]);
    }

    #[test]
    fn of_displays_alike_those_that_have_to_stay_are_given_first() {
        for main in [false, true] {
            let os = Arc::new(Fake::default());
            let made = os.host();
            made.set_keep(true).unwrap();
            session(&made, &[MODE; MAX_MADE_DISPLAYS]);
            // The last one is the Mac's main display, or the one the session opens on.
            let last = MAX_MADE_DISPLAYS as u32;
            let show = if main {
                os.main.store(last, Ordering::Relaxed);
                None
            } else {
                Some(Target::Display(DisplayId(last)))
            };
            let session = made.begin(client(), show);
            let mut make = [MODE; MAX_MADE_DISPLAYS];
            make[MAX_MADE_DISPLAYS - 1] = OTHER;
            let given = give(&session, &make);
            assert_eq!(given[0], Some(DisplayId(last)));
            assert!(given.iter().all(Option::is_some));
            assert_eq!(made.list().len(), MAX_MADE_DISPLAYS);
        }
    }

    #[test]
    fn a_display_whose_replacement_cannot_be_made_is_made_again_as_it_was() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        made.set_keep(true).unwrap();
        session(&made, &[MODE, MODE]);
        made.remove(&[1]);
        *os.refused.lock().unwrap() = Some(OTHER);
        let session = made.begin(client(), None);
        assert!(session.give(OTHER, &[]).is_err());
        assert_eq!(listed(&made), [(3, MODE)]);
        assert!(os.is_made_with(3, 0x04030202));
        assert_eq!(
            os.saved.lock().unwrap().displays[0].name,
            "DeskStream 2 for PC"
        );
        assert_eq!(session.give(WIDE, &[]), Ok(DisplayId(4)));
        assert_eq!(listed(&made), [(4, WIDE)]);
    }

    #[test]
    fn a_kept_main_display_goes_only_once_its_replacement_is_there() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        made.set_keep(true).unwrap();
        session(&made, &[MODE]);
        os.main.store(1, Ordering::Relaxed);
        let drops = os.drops();
        let (started, resume) = os.pause_creation();
        std::thread::scope(|scope| {
            let given = scope.spawn(|| session(&made, &[OTHER]).1);
            started.recv_timeout(WAIT).unwrap();
            assert!(os.is_made(1));
            resume.send(()).unwrap();
            assert_eq!(given.join().unwrap(), [2]);
        });
        assert_eq!(drops.recv_timeout(WAIT).unwrap(), 1);
        assert_eq!(listed(&made), [(2, OTHER)]);
    }

    #[test]
    fn a_shape_a_stream_asked_for_before_its_turn_is_given_rather_than_made_twice() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        let session = made.begin(client(), None);
        assert_eq!(session.give(OTHER, &[]), Ok(DisplayId(1)));
        assert_eq!(session.resolve(Target::Virtual(MODE)).unwrap().id, 2);
        assert_eq!(session.give(MODE, &[]), Ok(DisplayId(2)));
        assert_eq!(
            session.give(MODE, &[]),
            Ok(DisplayId(3)),
            "each of one shape is a display of its own"
        );
        assert_eq!(session.resolve(Target::Virtual(MODE)).unwrap().id, 2);
        drop(session);
        assert!(os.live.lock().unwrap().is_empty());
    }

    #[test]
    fn serials_use_little_endian_prefix_but_removal_requires_the_whole_fingerprint() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        made.set_keep(true).unwrap();
        give(&made.begin(client(), None), &[MODE, MODE]);
        assert!(os.is_made_with(1, 0x04030201));
        assert!(os.is_made_with(2, 0x04030202));
        let mut other = client();
        other.fingerprint.0[31] = 1;
        let session = made.begin(other, None);
        give(&session, &[MODE, OTHER]);
        assert!(!session.yours(1));
        assert!(session.remove(1).is_err());
        assert!(session.yours(3));
        assert!(os.is_made_with(3, 0x04030203));
        let listed = made.list();
        assert_eq!(listed[2].name, "DeskStream 3 for PC");
        assert_eq!(listed[2].mode, OTHER);
        assert!(session.resolve(Target::Display(DisplayId(99))).is_err());
        drop(session);
        let owner = made.begin(client(), None);
        assert!(owner.yours(1));
        owner.remove(1).unwrap();
        assert!(!owner.yours(1));
        owner
            .resolve(Target::Virtual(VirtualMode {
                refresh_hz: 60,
                ..MODE
            }))
            .unwrap();
        assert!(os.is_made_with(4, 0x04030201));
    }

    #[test]
    fn coming_display_is_listed_for_its_client_but_cannot_be_removed_yet() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        let session = made.begin(client(), None);
        let (started, resume) = os.pause_creation();
        std::thread::scope(|scope| {
            let making = scope.spawn(|| session.resolve(Target::Virtual(MODE)).unwrap());
            let id = started.recv_timeout(WAIT).unwrap();
            assert!(made.goes_with_session(id));
            assert!(!made.goes_with_session(99));
            assert!(session.yours(id));
            assert!(!session.yours(99));
            os.live.lock().unwrap().get_mut(&id).unwrap().0 += 1;
            assert!(!session.yours(id));
            os.live.lock().unwrap().get_mut(&id).unwrap().0 -= 1;
            assert!(session.remove(id).is_err());
            assert!(made.list().is_empty());
            resume.send(()).unwrap();
            assert_eq!(making.join().unwrap().id, id);
            assert!(session.yours(id));
        });
    }

    #[test]
    fn keep_changes_republish_after_saving_and_retain_used_or_shown_only() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        let (send, updates) = mpsc::channel();
        struct Updates(MadeDisplays, Sender<bool>);
        impl Publisher for Updates {
            fn republish(&self) {
                self.1.send(self.0.goes_with_session(1)).unwrap();
            }
        }
        let updates_from_host = Arc::new(Updates(made.clone(), send));
        made.set_publisher(Arc::downgrade(&updates_from_host) as Weak<dyn Publisher>);
        let first = made.begin(client(), None);
        give(&first, &[MODE; 3]);
        made.set_keep(true).unwrap();
        assert!(!updates.try_recv().unwrap());
        drop(first);
        let session = made.begin(client(), None);
        session.resolve(Target::Display(DisplayId(1))).unwrap();
        watch(&session, 0, 2);
        os.fail_save.store(true, Ordering::Relaxed);
        assert!(made.set_keep(false).unwrap_err().contains("disk full"));
        assert!(made.keeps());
        assert_eq!(made.list().len(), 3);
        assert!(updates.try_recv().is_err());
        os.fail_save.store(false, Ordering::Relaxed);
        let drops = os.drops();
        made.set_keep(false).unwrap();
        assert!(updates.try_recv().unwrap());
        assert_eq!(drops.recv_timeout(WAIT).unwrap(), 3);
        assert_eq!(made.list().iter().map(|d| d.id).collect::<Vec<_>>(), [1, 2]);
        assert!(os.saved.lock().unwrap().displays.is_empty());
        drop(session);
        assert!(os.live.lock().unwrap().is_empty());
    }

    #[test]
    fn removal_waits_for_the_last_stream_to_leave_or_stop() {
        for last_stops in [false, true] {
            let os = Arc::new(Fake::default());
            let made = os.host();
            made.set_keep(true).unwrap();
            let session = made.begin(client(), None);
            let id = session.resolve(Target::Virtual(MODE)).unwrap().id;
            let (shown, first) = watch(&session, 0, id);
            let (_, second) = watch(&session, 1, id);
            session.remove(id).unwrap();
            assert_eq!(first.try_recv().unwrap(), StreamRequest::ShowMain);
            assert_eq!(
                second.try_recv().unwrap(),
                StreamRequest::DisplayGone(DisplayId(id))
            );
            assert!(!session.yours(id));
            assert!(made.list().is_empty());
            assert!(os.saved.lock().unwrap().displays.is_empty());
            if last_stops {
                shown.store(99, Ordering::Release);
                session.left(id);
                assert!(os.is_made(id));
                session.unwatch(1, id);
            } else {
                session.unwatch(1, id);
                assert!(os.is_made(id));
                shown.store(99, Ordering::Release);
                session.left(id);
            }
            assert!(!os.is_made(id));
        }
    }

    #[test]
    fn main_display_is_released_without_waiting_for_the_watching_stream() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        let session = made.begin(client(), None);
        let id = session.resolve(Target::Virtual(MODE)).unwrap().id;
        os.main.store(id, Ordering::Relaxed);
        let (_, stream) = watch(&session, 0, id);
        let drops = os.drops();
        made.remove(&[id]);
        assert_eq!(
            stream.try_recv().unwrap(),
            StreamRequest::DisplayGone(DisplayId(id))
        );
        assert_eq!(drops.recv_timeout(WAIT).unwrap(), id);
    }

    fn restart(os: &Arc<Fake>) -> MadeDisplays {
        let made = os.host();
        made.set_keep(true).unwrap();
        give(&made.begin(client(), None), &[MODE, OTHER]);
        made.shutdown();
        assert!(os.live.lock().unwrap().is_empty());
        os.host()
    }

    #[test]
    fn immediate_session_reuses_restored_displays_without_acquiring_ownership() {
        let os = Arc::new(Fake::default());
        let made = restart(&os);
        let (started, resume) = os.pause_creation();
        made.restore();
        let mut other = client();
        other.fingerprint.0[31] = 1;
        let session = made.begin(other, None);
        let id = started.recv_timeout(WAIT).unwrap();
        assert!(!session.yours(id));
        assert!(made.shared.making.try_lock().is_err());
        resume.send(()).unwrap();
        assert_eq!(
            give(&session, &[OTHER, MODE]),
            [Some(DisplayId(4)), Some(DisplayId(id))]
        );
        assert!(!session.yours(id));
        assert!(os.is_made_with(id, 0x04030201));
        drop(session);
        assert!(made.begin(client(), None).yours(id));
    }

    #[test]
    fn disabling_keep_mid_restore_releases_the_in_flight_display_and_skips_the_rest() {
        let os = Arc::new(Fake::default());
        let made = restart(&os);
        let (started, resume) = os.pause_creation();
        made.restore();
        let id = started.recv_timeout(WAIT).unwrap();
        made.set_keep(false).unwrap();
        resume.send(()).unwrap();
        let _finished = made.shared.making();
        assert!(!os.is_made(id));
        assert!(made.list().is_empty());
        assert_eq!(os.next.load(Ordering::Relaxed), 3);
        let saved = os.saved.lock().unwrap();
        assert!(!saved.keep);
        assert!(saved.displays.is_empty());
    }

    #[test]
    fn unexpected_loss_notifies_only_watchers_and_forgets_the_kept_display() {
        let os = Arc::new(Fake::default());
        let made = os.host();
        made.set_keep(true).unwrap();
        let session = made.begin(client(), None);
        let id = session.resolve(Target::Virtual(MODE)).unwrap().id;
        let (_, first) = watch(&session, 0, id);
        let (_, second) = watch(&session, 1, id);
        let (_, other) = watch(&session, 2, 99);
        os.lose(id);
        for stream in [first, second] {
            assert_eq!(
                stream.try_recv().unwrap(),
                StreamRequest::DisplayGone(DisplayId(id))
            );
        }
        assert!(other.try_recv().is_err());
        assert!(!session.yours(id));
        assert!(os.saved.lock().unwrap().displays.is_empty());
        assert_ne!(session.resolve(Target::Virtual(MODE)).unwrap().id, id);
    }
}
