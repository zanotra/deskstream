//! The Mac's displays: which a session can show, what each is called, and telling the host when
//! they change.

use std::collections::HashMap;
use std::ffi::c_void;

use deskstream_net::host::Host;
use deskstream_proto::control::{self, DisplayBounds, DisplayId};
use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_app_kit::NSScreen;
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayChangeSummaryFlags, CGDisplayCopyDisplayMode,
    CGDisplayIsMain, CGDisplayMirrorsDisplay, CGDisplayMode,
    CGDisplayRegisterReconfigurationCallback, CGDisplayRemoveReconfigurationCallback, CGError,
    CGGetOnlineDisplayList, kCGNullDirectDisplay,
};
use objc2_foundation::{NSNumber, ns_string};
use tracing::warn;

use super::made_displays::MadeDisplays;

/// More than the protocol lists, so mirrors left out still leave room.
const MAX_ONLINE: usize = 32;

#[derive(Clone, Copy, Debug)]
pub struct Display {
    pub id: CGDirectDisplayID,
    /// The display's backing size in pixels, twice the points on a Retina display.
    pub pixels: (u32, u32),
    pub refresh_hz: f64,
}

impl Display {
    fn read(id: CGDirectDisplayID) -> Self {
        let bounds = CGDisplayBounds(id);
        let mode = CGDisplayCopyDisplayMode(id);
        let mode = mode.as_deref();
        let (mut width, mut height) = (
            CGDisplayMode::pixel_width(mode) as u32,
            CGDisplayMode::pixel_height(mode) as u32,
        );
        if width == 0 || height == 0 {
            (width, height) = (bounds.size.width as u32, bounds.size.height as u32);
        }
        Self {
            id,
            pixels: (width, height),
            refresh_hz: CGDisplayMode::refresh_rate(mode),
        }
    }
}

/// The displays showing a picture of their own: online and not mirroring another. Online rather
/// than active, which leaves out a sleeping display that a session would wake.
pub(super) fn shown() -> Vec<CGDirectDisplayID> {
    let mut ids = [0; MAX_ONLINE];
    let mut count = 0;
    // SAFETY: the buffer holds MAX_ONLINE ids and the count is a valid out pointer.
    let error = unsafe { CGGetOnlineDisplayList(MAX_ONLINE as u32, ids.as_mut_ptr(), &mut count) };
    if error != CGError::Success {
        warn!(?error, "could not list the displays");
        return Vec::new();
    }
    ids[..count as usize]
        .iter()
        .copied()
        .filter(|&id| CGDisplayMirrorsDisplay(id) == kCGNullDirectDisplay)
        .collect()
}

/// Whether macOS lists `id` among the displays a session can show.
pub fn is_online(id: CGDirectDisplayID) -> bool {
    shown().contains(&id)
}

pub fn is_main(id: CGDirectDisplayID) -> bool {
    CGDisplayIsMain(id)
}

/// The display a session shows: `wanted` while it is still shown, else the main display.
pub fn find(wanted: Option<DisplayId>) -> Result<Display, String> {
    let shown = shown();
    let id = match wanted {
        Some(DisplayId(id)) => shown
            .into_iter()
            .find(|&shown| shown == id)
            .ok_or_else(|| format!("the Mac no longer shows display {id}"))?,
        None => shown
            .into_iter()
            .find(|&id| CGDisplayIsMain(id))
            .ok_or("the Mac shows no main display")?,
    };
    Ok(Display::read(id))
}

/// Every display a session can show, as clients see them. AppKit alone knows their names.
fn list(mtm: MainThreadMarker, made: &MadeDisplays) -> Vec<control::Display> {
    let names = names(mtm);
    shown()
        .into_iter()
        .map(|id| {
            let display = Display::read(id);
            let bounds = CGDisplayBounds(id);
            control::Display {
                id: DisplayId(id),
                name: names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("Display {id}")),
                bounds: DisplayBounds {
                    x: bounds.origin.x as i32,
                    y: bounds.origin.y as i32,
                    width: bounds.size.width as u32,
                    height: bounds.size.height as u32,
                },
                pixels: display.pixels,
                refresh_hz: display.refresh_hz.round() as u32,
                main: CGDisplayIsMain(id),
                for_session: made.goes_with_session(id),
                yours: false,
            }
        })
        .collect()
}

/// Each screen's name by its display id, such as "Built-in Retina Display".
fn names(mtm: MainThreadMarker) -> HashMap<CGDirectDisplayID, String> {
    NSScreen::screens(mtm)
        .iter()
        .filter_map(|screen| {
            let number = screen
                .deviceDescription()
                .objectForKey(ns_string!("NSScreenNumber"))?;
            let number = number.downcast::<NSNumber>().ok()?;
            Some((
                number.unsignedIntValue(),
                screen.localizedName().to_string(),
            ))
        })
        .collect()
}

/// What the display list is made from.
type Published = (Host, MadeDisplays);

/// Keeps the display reconfiguration callback alive until dropped.
pub struct DisplayPublisher {
    published: Option<*mut Published>,
}

impl Drop for DisplayPublisher {
    fn drop(&mut self) {
        if let Some(published) = self.published.take() {
            // SAFETY: `published` was registered in `publish` and is removed before freeing.
            unsafe {
                CGDisplayRemoveReconfigurationCallback(Some(reconfigured), published.cast());
                drop(Box::from_raw(published));
            }
        }
    }
}

/// Tells `host` the displays now and after every change, until the returned publisher is dropped.
pub fn publish(mtm: MainThreadMarker, host: Host, made: MadeDisplays) -> DisplayPublisher {
    host.set_displays(list(mtm, &made));
    let published = Box::into_raw(Box::new((host, made)));
    // SAFETY: `published` stays alive until `DisplayPublisher::drop` unregisters the callback.
    let error =
        unsafe { CGDisplayRegisterReconfigurationCallback(Some(reconfigured), published.cast()) };
    if error != CGError::Success {
        warn!(?error, "will not notice displays changing");
        // SAFETY: registration failed, so CoreGraphics never stored `published`.
        unsafe { drop(Box::from_raw(published)) };
        return DisplayPublisher { published: None };
    }
    DisplayPublisher {
        published: Some(published),
    }
}

/// Called for each display before and after a change. Names need AppKit, so the list is made
/// again on the main thread; repeats for one change leave the host's list as it was.
unsafe extern "C-unwind" fn reconfigured(
    _display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    user_info: *mut c_void,
) {
    if flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag) {
        return;
    }
    // SAFETY: `publish` registered `user_info` and `DisplayPublisher::drop` removes the callback
    // before freeing it.
    let (host, made): &Published = unsafe { &*user_info.cast::<Published>() };
    republish(host.clone(), made.clone());
}

/// Tells `host` the displays again, from the main thread.
pub(super) fn republish(host: Host, made: MadeDisplays) {
    DispatchQueue::main().exec_async(move || {
        if let Some(mtm) = MainThreadMarker::new() {
            host.set_displays(list(mtm, &made));
        }
    });
}
