//! The Mac's displays: which a session can show, what each is called, and telling the host when
//! they change.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;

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

pub(super) use crate::made_displays::Display;
use crate::made_displays::{MadeDisplays, Publisher};

/// More than the protocol lists, so mirrors left out still leave room.
const MAX_ONLINE: usize = 32;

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

struct Published {
    host: Host,
    made: MadeDisplays,
}

impl Publisher for Published {
    fn republish(&self) {
        let (host, made) = (self.host.clone(), self.made.clone());
        DispatchQueue::main().exec_async(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                host.set_displays(list(mtm, &made));
            }
        });
    }
}

/// Keeps updates from both CoreGraphics and the keep setting alive until dropped.
pub struct DisplayPublisher {
    published: Arc<Published>,
    registered: bool,
}

impl Drop for DisplayPublisher {
    fn drop(&mut self) {
        if self.registered {
            // SAFETY: the Arc keeps the callback context alive until unregistration.
            unsafe {
                CGDisplayRemoveReconfigurationCallback(
                    Some(reconfigured),
                    Arc::as_ptr(&self.published).cast_mut().cast(),
                );
            }
        }
    }
}

/// Tells `host` the displays now and after every change, until the returned publisher is dropped.
pub fn publish(mtm: MainThreadMarker, host: Host, made: MadeDisplays) -> DisplayPublisher {
    let published = Arc::new(Published { host, made });
    let publisher = Arc::downgrade(&published);
    published.made.set_publisher(publisher);
    published.host.set_displays(list(mtm, &published.made));
    // SAFETY: the Arc stays alive until DisplayPublisher unregisters the callback.
    let error = unsafe {
        CGDisplayRegisterReconfigurationCallback(
            Some(reconfigured),
            Arc::as_ptr(&published).cast_mut().cast(),
        )
    };
    if error != CGError::Success {
        warn!(?error, "will not notice displays changing");
    }
    DisplayPublisher {
        published,
        registered: error == CGError::Success,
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
    // SAFETY: DisplayPublisher owns the context throughout registration.
    let published = unsafe { &*user_info.cast::<Published>() };
    published.republish();
}
