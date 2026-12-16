//! An event tap that takes the keyboard while the session window is in front, before macOS acts
//! on system shortcuts such as Command+Tab and Command+Space, so they reach the host. macOS
//! allows one only with the Accessibility permission; without it the window's own event monitor
//! takes the keys it can.

use std::cell::OnceCell;
use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_core_foundation::{
    CFMachPort, CFRetained, CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventTapProxy, CGEventType,
};

use super::window::SessionView;

struct Context {
    view: Retained<SessionView>,
    /// The tap itself, to turn it back on when macOS turns it off.
    port: OnceCell<CFRetained<CFMachPort>>,
}

pub struct Tap {
    source: CFRetained<CFRunLoopSource>,
    /// Boxed so the callback's pointer to it stays valid; dropped after the tap is removed.
    context: Box<Context>,
}

impl Tap {
    /// Installs the tap on the main run loop, or returns None without the permission.
    pub fn install(view: &Retained<SessionView>) -> Option<Self> {
        let context = Box::new(Context {
            view: view.clone(),
            port: OnceCell::new(),
        });
        let mask = [
            CGEventType::KeyDown,
            CGEventType::KeyUp,
            CGEventType::FlagsChanged,
        ]
        .iter()
        .fold(0u64, |mask, kind| mask | (1 << kind.0));
        // SAFETY: the callback's refcon is the boxed context, which outlives the tap: Drop
        // removes the tap before the box goes.
        let port = unsafe {
            CGEvent::tap_create(
                CGEventTapLocation::SessionEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                mask,
                Some(callback),
                ptr::from_ref(&*context).cast_mut().cast(),
            )
        }?;
        let source = CFMachPort::new_run_loop_source(None, Some(&port), 0)?;
        // SAFETY: a framework constant.
        let modes = unsafe { kCFRunLoopCommonModes };
        CFRunLoop::main()?.add_source(Some(&source), modes);
        CGEvent::tap_enable(&port, true);
        let _ = context.port.set(port);
        Some(Self { source, context })
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        if let Some(port) = self.context.port.get() {
            CGEvent::tap_enable(port, false);
            port.invalidate();
        }
        // SAFETY: a framework constant.
        let modes = unsafe { kCFRunLoopCommonModes };
        if let Some(main) = CFRunLoop::main() {
            main.remove_source(Some(&self.source), modes);
        }
    }
}

unsafe extern "C-unwind" fn callback(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    refcon: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: the refcon is the tap's boxed context, alive while the tap is installed.
    let context = unsafe { &*refcon.cast::<Context>() };
    if kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput {
        if let Some(port) = context.port.get() {
            CGEvent::tap_enable(port, true);
        }
        return event.as_ptr();
    }
    // The tap's source is on the main run loop, so this is the main thread.
    if MainThreadMarker::new().is_none() || !context.view.has_keyboard() {
        return event.as_ptr();
    }
    // SAFETY: the event is alive for the callback's call.
    let cg = Some(unsafe { event.as_ref() });
    let keycode = CGEvent::integer_value_field(cg, CGEventField::KeyboardEventKeycode) as u16;
    match kind {
        CGEventType::KeyDown => context.view.key(keycode, true),
        CGEventType::KeyUp => context.view.key(keycode, false),
        CGEventType::FlagsChanged => context.view.flags_changed(keycode, CGEvent::flags(cg).0),
        _ => return event.as_ptr(),
    }
    // Taken: macOS and the window never see it.
    ptr::null_mut()
}
