//! The session window: an AppKit window on the main thread showing the host's screen through a
//! CAMetalLayer, sending keyboard and mouse to the host. Keys come from a local event monitor,
//! which sees Command shortcuts before the menu would and key releases AppKit drops while Command
//! is down; with Accessibility granted, an event tap takes them first, system shortcuts such as
//! Command+Tab included, while the window is in front. The host's pointer is this window's
//! cursor, so it moves without waiting for the network.

use std::cell::RefCell;
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context, Result};
use block2::RcBlock;
use deskstream_net::client::ClientSession;
use deskstream_proto::control::{CursorImage, Display, StreamInfo, Target};
use deskstream_proto::input::MouseButton;
use deskstream_proto::keys::{CAPS_LOCK, usage_from_mac_keycode};
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy,
    NSApplicationDidChangeScreenParametersNotification, NSBackingStoreType, NSCursor, NSEvent,
    NSEventMask, NSEventModifierFlags, NSEventType, NSScreen, NSTrackingArea,
    NSTrackingAreaOptions, NSWindow, NSWindowCollectionBehavior, NSWindowDelegate,
    NSWindowOcclusionState, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::{CFRetained, CFUUID};
use objc2_core_graphics::{CGColor, CGDirectDisplayID};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSNumber, NSObject, NSObjectNSDelayedPerforming,
    NSObjectProtocol, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString,
    ns_string,
};
use objc2_metal::MTLPixelFormat;
use objc2_quartz_core::{CADisplayLink, CAMetalLayer};
use tokio::sync::watch;
use tracing::debug;

use super::convert::Converter;
use super::cursor::{around, cursor, invisible_cursor};
use super::render::{Layers, MacPipeline, OVERLAY_LAYERS, Refreshed, overlay_layer};
use super::tap::Tap;
use crate::data::Data;
use crate::geometry::Rect;
use crate::keymap::{FlagChange, from_mac_flags};
use crate::menu::{self, Menu};
use crate::places::{Fill, Place, Places};
use crate::render::{self, Feed};
use crate::session::{Screen, Videos};
use crate::sound::Sound;
use crate::window::{Command, Delta, Ending, Event, Position, Window};
use crate::{Ended, View};

/// The display the window opens on.
pub struct SessionScreen {
    screen: Retained<NSScreen>,
    pub size: Screen,
    refresh_hz: Option<f64>,
}

/// The display the session's window was left on, by `places`, else the main one.
pub fn session_screen(mtm: MainThreadMarker, places: &Places) -> Result<SessionScreen> {
    // The one with the menu bar comes first.
    let screens = NSScreen::screens(mtm).to_vec();
    let names: Vec<String> = screens.iter().map(|screen| name(screen)).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let screen = places
        .order(1, &names)
        .first()
        .map(|&first| screens[first].clone())
        .context("macOS reports no display")?;
    let fps = screen.maximumFramesPerSecond();
    Ok(SessionScreen {
        size: mode(&screen),
        refresh_hz: (fps > 0).then_some(fps as f64),
        screen,
    })
}

/// `screen`'s size in pixels and its refresh rate.
fn mode(screen: &NSScreen) -> Screen {
    let scale = screen.backingScaleFactor();
    let size = screen.frame().size;
    Screen {
        width: (size.width * scale).round() as u32,
        height: (size.height * scale).round() as u32,
        refresh: u32::try_from(screen.maximumFramesPerSecond()).unwrap_or(60),
    }
}

#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: CGDirectDisplayID) -> *mut CFUUID;
}

/// The UUID macOS gives `screen`'s monitor, since its `CGDirectDisplayID` can be another after a
/// restart. Nothing when macOS does not say.
fn name(screen: &NSScreen) -> String {
    let uuid = || {
        let number = screen
            .deviceDescription()
            .objectForKey(ns_string!("NSScreenNumber"))?
            .downcast::<NSNumber>()
            .ok()?;
        // SAFETY: a plain call; the result is a +1 CFUUID or null.
        let uuid = unsafe { CGDisplayCreateUUIDFromDisplayID(number.unsignedIntValue()) };
        // SAFETY: the UUID is ours to release.
        let uuid = unsafe { CFRetained::from_raw(NonNull::new(uuid)?) };
        CFUUID::new_string(None, Some(&uuid)).map(|text| text.to_string())
    };
    uuid().unwrap_or_default()
}

/// A rectangle in AppKit's screen points, whose origin is the bottom left: `top` holds its bottom
/// edge. Placing and finding displays need no more than that.
fn points(rect: NSRect) -> Rect {
    Rect {
        left: rect.origin.x.floor() as i32,
        top: rect.origin.y.floor() as i32,
        width: rect.size.width as i32,
        height: rect.size.height as i32,
    }
}

/// How long after the window last moved or changed size it counts as at rest, in seconds.
const SETTLED_AFTER: f64 = 0.3;

struct State {
    controls: Rc<Window>,
    host_pointer: watch::Receiver<Option<CursorImage>>,
    /// The host's pointer at `pointer_scale` window pixels per video pixel.
    cursor: Retained<NSCursor>,
    pointer_scale: f64,
    /// The host's displays and the stream, for switching between them.
    displays: watch::Receiver<Vec<Display>>,
    stream: watch::Receiver<StreamInfo>,
    places: Places,
    /// The display the person left the window on, by [`name`]. On another, macOS put it there.
    left_on: String,
    /// The person moved the window since it last came to rest.
    moved: bool,
    /// The window's frame for when it leaves full screen, from when it starts to enter it.
    windowed: Option<Rect>,
}

pub struct ViewIvars {
    state: RefCell<Option<State>>,
    refreshed: Arc<Refreshed>,
}

define_class!(
    // SAFETY: NSView may be subclassed; the class adds no Drop and only overrides event and
    // delegate methods with their documented signatures.
    #[unsafe(super(objc2_app_kit::NSView, objc2_app_kit::NSResponder, objc2_foundation::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DeskstreamSessionView"]
    #[ivars = ViewIvars]
    pub struct SessionView;

    impl SessionView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        // Positions from the top left, as the protocol has them.
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        // A click that brings the window forward also reaches the host.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.moved(event);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.moved(event);
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.moved(event);
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.moved(event);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.button(event, true);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.button(event, false);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.button(event, true);
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.button(event, false);
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.button(event, true);
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.button(event, false);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            self.scrolled(event);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.dispatch(Event::Leave);
        }

        // The display link's callback, on each refresh of the window's display.
        #[unsafe(method(displayRefreshed:))]
        fn display_refreshed(&self, link: &CADisplayLink) {
            let refreshed = &self.ivars().refreshed;
            if !refreshed.needed() {
                link.invalidate();
                return;
            }
            let fixed = self.window().and_then(|window| window.screen()).is_some_and(|screen| {
                screen.maximumRefreshInterval() - screen.minimumRefreshInterval() < 1e-4
            });
            refreshed.record(link.timestamp(), link.targetTimestamp(), fixed);
        }

        // The host's pointer over the video, and this Mac's arrow elsewhere: on the menu's
        // button, and everywhere while the menu is open or its button is pressed.
        /// A display was connected, went away or changed its mode.
        #[unsafe(method(displaysChanged:))]
        fn displays_changed(&self, _notification: &NSNotification) {
            self.settle_soon();
        }

        #[unsafe(method(settle:))]
        fn settle(&self, _nothing: Option<&AnyObject>) {
            // A drag that pauses is not over.
            if NSEvent::pressedMouseButtons() != 0 {
                self.settle_soon();
            } else {
                self.settled();
            }
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            let found = self.with_state(|state| {
                let menu = state.controls.shared.with_menu(|menu| {
                    let arrow = menu.is_open() || menu.pressed();
                    (arrow, menu.shows().then(|| menu.button()))
                });
                (state.cursor.clone(), menu)
            });
            let Some((cursor, menu)) = found else {
                return;
            };
            let video = self.video_points();
            match menu {
                (true, _) => {}
                (false, Some(button)) => {
                    let button = NSRect::new(
                        NSPoint::new(button.x.into(), button.y.into()),
                        NSSize::new(button.width.into(), button.height.into()),
                    );
                    for part in around(video, button) {
                        self.addCursorRect_cursor(part, &cursor);
                    }
                }
                (false, None) => self.addCursorRect_cursor(video, &cursor),
            }
        }
    }

    unsafe impl NSObjectProtocol for SessionView {}

    unsafe impl NSWindowDelegate for SessionView {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            self.settled();
            self.dispatch(Event::LostFocus);
            let app = NSApplication::sharedApplication(self.mtm());
            app.stop(None);
            // stop: ends the loop only after the next event, which may never come.
            let wake = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                NSEventType::ApplicationDefined,
                NSPoint::new(0.0, 0.0),
                NSEventModifierFlags(0),
                0.0,
                0,
                None,
                0,
                0,
                0,
            );
            if let Some(wake) = wake {
                app.postEvent_atStart(&wake, true);
            }
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            self.dispatch(Event::LostFocus);
        }

        #[unsafe(method(windowWillEnterFullScreen:))]
        fn window_will_enter_full_screen(&self, _notification: &NSNotification) {
            let frame = self.window().map(|window| points(window.frame()));
            self.with_state(|state| state.windowed = frame);
        }

        #[unsafe(method(windowDidFailToEnterFullScreen:))]
        fn window_did_fail_to_enter_full_screen(&self, _window: &NSWindow) {
            self.with_state(|state| state.windowed = None);
        }

        #[unsafe(method(windowDidEnterFullScreen:))]
        fn window_did_enter_full_screen(&self, _notification: &NSNotification) {
            self.with_state(|state| state.controls.shared.set_fullscreen(true));
            self.settled();
        }

        #[unsafe(method(windowDidExitFullScreen:))]
        fn window_did_exit_full_screen(&self, _notification: &NSNotification) {
            self.with_state(|state| {
                state.windowed = None;
                state.controls.shared.set_fullscreen(false);
            });
            self.settled();
        }

        #[unsafe(method(windowDidChangeScreen:))]
        fn window_did_change_screen(&self, _notification: &NSNotification) {
            let connected = NSScreen::screens(self.mtm());
            self.with_state(|state| {
                // Else macOS moved it, since its display went away.
                state.moved |= connected.iter().any(|screen| name(&screen) == state.left_on);
            });
            self.settle_soon();
        }

        #[unsafe(method(windowDidMove:))]
        fn window_did_move(&self, _notification: &NSNotification) {
            self.settle_soon();
        }

        // Only as the person starts to drag the window.
        #[unsafe(method(windowWillMove:))]
        fn window_will_move(&self, _notification: &NSNotification) {
            self.with_state(|state| state.moved = true);
        }

        // Minimized, hidden with its app, on another Space or covered by other windows.
        #[unsafe(method(windowDidChangeOcclusionState:))]
        fn window_did_change_occlusion_state(&self, _notification: &NSNotification) {
            let Some(window) = self.window() else {
                return;
            };
            let hidden = !window.occlusionState().contains(NSWindowOcclusionState::Visible);
            self.with_state(|state| state.controls.shared.set_hidden(hidden));
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            self.resized();
        }

        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn window_did_change_backing_properties(&self, _notification: &NSNotification) {
            self.resized();
        }
    }
);

impl SessionView {
    fn new(mtm: MainThreadMarker, frame: NSRect, refreshed: Arc<Refreshed>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars {
            state: RefCell::new(None),
            refreshed,
        });
        // SAFETY: NSView's designated initializer.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    /// Runs `f` on the session's state. AppKit calls can call back into the view, so `f` must
    /// not make them; a re-entrant call finds the state busy and does nothing.
    fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> Option<R> {
        self.ivars().state.try_borrow_mut().ok()?.as_mut().map(f)
    }

    fn dispatch(&self, event: Event) {
        let Some(controls) = self.with_state(|state| Rc::clone(&state.controls)) else {
            return;
        };
        let effects = controls.dispatch(event);
        if effects.cursor_dirty
            && let Some(window) = self.window()
        {
            window.invalidateCursorRectsForView(self);
        }
        match effects.command {
            Some(Command::ToggleFullscreen) => {
                if let Some(window) = self.window() {
                    window.toggleFullScreen(None);
                }
            }
            Some(Command::Disconnect) => {
                if let Some(window) = self.window() {
                    window.close();
                }
            }
            Some(Command::Show(show)) => {
                self.with_state(|state| {
                    let current = state.stream.borrow().display;
                    match show.choose(&state.displays.borrow(), current, &[]) {
                        Some(display) => controls.input.show(Target::Display(display)),
                        None => debug!("the host has no such display"),
                    }
                });
            }
            Some(Command::Video(mode)) => controls.video(mode),
            Some(
                command @ (Command::OpenWindow(_)
                | Command::RemoveDisplay(_)
                | Command::MakeDisplay
                | Command::ToggleMicrophone),
            ) => debug!(?command, "unsupported Mac session command"),
            None => {}
        }
    }

    fn position(&self, event: &NSEvent) -> Position {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        let scale = self.scale();
        Position {
            point: menu::Point {
                x: point.x as f32,
                y: point.y as f32,
            },
            pixel: (
                (point.x * scale).floor() as i32,
                (point.y * scale).floor() as i32,
            ),
            // The session has one window here.
            elsewhere: None,
        }
    }

    fn scale(&self) -> f64 {
        self.window()
            .map_or(1.0, |window| window.backingScaleFactor())
    }

    /// The view's size in pixels, which the drawable matches.
    fn pixel_size(&self) -> (u32, u32) {
        let size = self.bounds().size;
        let scale = self.scale();
        (
            (size.width * scale).round() as u32,
            (size.height * scale).round() as u32,
        )
    }

    /// Where the video is in the view, in pixels.
    fn video_rect(&self) -> Rect {
        self.with_state(|state| state.controls.video_rect())
            .unwrap_or_default()
    }

    fn video_points(&self) -> NSRect {
        let video = self.video_rect();
        let scale = self.scale();
        NSRect::new(
            NSPoint::new(f64::from(video.left) / scale, f64::from(video.top) / scale),
            NSSize::new(
                f64::from(video.width) / scale,
                f64::from(video.height) / scale,
            ),
        )
    }

    fn moved(&self, event: &NSEvent) {
        self.dispatch(Event::Move(self.position(event)));
    }

    fn button(&self, event: &NSEvent, down: bool) {
        let which = match event.buttonNumber() {
            0 => MouseButton::Left,
            1 => MouseButton::Right,
            2 => MouseButton::Middle,
            3 => MouseButton::Back,
            4 => MouseButton::Forward,
            _ => return,
        };
        self.dispatch(Event::Button {
            button: which,
            down,
            at: self.position(event),
        });
    }

    fn scrolled(&self, event: &NSEvent) {
        self.dispatch(Event::Scroll {
            at: Some(self.position(event).point),
            delta: Delta::Fractional {
                dx: event.scrollingDeltaX(),
                dy: event.scrollingDeltaY(),
                precise: event.hasPreciseScrollingDeltas(),
            },
        });
    }

    /// A key on the keyboard by its macOS virtual key code.
    pub fn key(&self, keycode: u16, down: bool) {
        if let Some(usage) = usage_from_mac_keycode(keycode) {
            self.usage(usage, down);
        }
    }

    /// A modifier key's change, from its virtual key code and the modifier flags after it.
    pub fn flags_changed(&self, keycode: u16, flags: u64) {
        match from_mac_flags(keycode, flags) {
            Some(FlagChange::Key { usage, down }) => self.usage(usage, down),
            // The host toggles Caps Lock on a press.
            Some(FlagChange::CapsLock) => {
                self.usage(CAPS_LOCK, true);
                self.usage(CAPS_LOCK, false);
            }
            None => {}
        }
    }

    fn usage(&self, usage: u16, down: bool) {
        self.dispatch(Event::Key { usage, down });
    }

    /// Whether key events go to the host now: the window is in front and has the keyboard.
    pub fn has_keyboard(&self) -> bool {
        NSApplication::sharedApplication(self.mtm()).isActive()
            && self.window().is_some_and(|window| window.isKeyWindow())
    }

    fn resized(&self) {
        let size = self.pixel_size();
        let scale = self.scale() as f32;
        self.with_state(|state| state.controls.shared.set_window(size, scale));
        self.update_pointer();
        self.settle_soon();
    }

    /// Calls [`settled`](Self::settled) once the window has been left alone for a moment.
    fn settle_soon(&self) {
        // SAFETY: the view implements the selector and takes no argument with it. `run` cancels
        // the last one.
        unsafe {
            self.cancel_settling();
            self.performSelector_withObject_afterDelay(sel!(settle:), None, SETTLED_AFTER);
        }
    }

    fn cancel_settling(&self) {
        // SAFETY: the view implements the selector.
        unsafe {
            NSObject::cancelPreviousPerformRequestsWithTarget_selector_object(
                self,
                sel!(settle:),
                None,
            );
        }
    }

    /// The window came to rest, perhaps on another display or on one whose mode changed: asks for
    /// a stream that fits it there, and keeps its place for the next session with the host. On
    /// another display because its own went away, it still counts as left where it was.
    fn settled(&self) {
        let Some(window) = self.window() else {
            return;
        };
        let Some(screen) = window.screen() else {
            return;
        };
        let (frame, area) = (points(window.frame()), points(screen.visibleFrame()));
        let (monitor, mode) = (name(&screen), mode(&screen));
        self.with_state(|state| {
            state.controls.follow(mode);
            if std::mem::take(&mut state.moved) {
                state.left_on.clone_from(&monitor);
            }
            if state.left_on != monitor {
                return;
            }
            let fill = if state.windowed.is_some() {
                Fill::FullScreen
            } else {
                Fill::Window
            };
            let normal = state.windowed.unwrap_or(frame);
            let window = Rect {
                left: normal.left - area.left,
                top: normal.top - area.top,
                ..normal
            };
            let place = Place {
                monitor,
                fill,
                window,
            };
            state.places.leave(0, place);
        });
    }

    /// Remakes the host's pointer when its shape or the video's scale changed, so it stays the
    /// size it has in the video.
    fn update_pointer(&self) {
        let video = self.video_rect();
        if video.width <= 0 {
            return;
        }
        let backing = self.scale();
        let changed = self.with_state(|state| {
            let scale = f64::from(video.width) / f64::from(state.controls.shared.video_size().0);
            // An error means the session ended; the last shape stays until the window closes.
            let shape_changed = state.host_pointer.has_changed().unwrap_or(false);
            if !shape_changed && scale == state.pointer_scale {
                return None;
            }
            state.pointer_scale = scale;
            Some((scale, state.host_pointer.borrow_and_update().clone()))
        });
        let Some(Some((scale, image))) = changed else {
            return;
        };
        // Creating a cursor can call AppKit. Release both the state and watch borrows first.
        let cursor = match image {
            // Hidden, or not said yet: any pointer is in the video.
            None => invisible_cursor(),
            Some(image) => cursor(&image, scale, backing).unwrap_or_else(|| {
                eprintln!(
                    "showing an arrow for the host's {}x{} pointer",
                    image.width, image.height
                );
                NSCursor::arrowCursor()
            }),
        };
        let next = cursor.clone();
        let previous = self.with_state(|state| std::mem::replace(&mut state.cursor, next));
        drop(previous);
        if let Some(window) = self.window() {
            window.invalidateCursorRectsForView(self);
            let inside =
                self.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
            let video = self.video_points();
            let over_video = inside.x >= video.origin.x
                && inside.x < video.origin.x + video.size.width
                && inside.y >= video.origin.y
                && inside.y < video.origin.y + video.size.height;
            let point = menu::Point {
                x: inside.x as f32,
                y: inside.y as f32,
            };
            let arrow = self
                .with_state(|state| state.controls.shared.with_menu(|menu| menu.arrow(point)))
                == Some(true);
            if window.isKeyWindow() && over_video && !arrow {
                cursor.set();
            }
        }
    }
}

/// Closes the window from any thread.
fn close_later(window: &Arc<MainThreadBound<Retained<NSWindow>>>) {
    let window = Arc::clone(window);
    DispatchQueue::main().exec_async(move || {
        if let Some(mtm) = MainThreadMarker::new() {
            window.get(mtm).close();
        }
    });
}

/// Shows the session until the user closes the window or the session ends.
#[allow(clippy::too_many_arguments)]
pub fn run(
    mtm: MainThreadMarker,
    runtime: &tokio::runtime::Runtime,
    session: &ClientSession,
    converter: Converter,
    feed: Feed,
    view: View,
    screen: SessionScreen,
    places: Places,
    sound: Option<Sound>,
    videos: Videos,
    data: &Data,
) -> Result<Ended> {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let window_settings = view.settings.window;
    let menu = Menu::new(
        window_settings.menu_button_at,
        window_settings.menu_button,
        NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion(),
    );
    let shared = Arc::new(feed.shared(menu, videos));
    if view.settings.overlay.at_start {
        shared.toggle_stats();
    }

    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable;
    let (area, opens_on) = (points(screen.screen.visibleFrame()), name(&screen.screen));
    let left = places.get(0).filter(|place| place.monitor == opens_on);
    let fullscreen = left.is_none_or(|place| place.fill == Fill::FullScreen);
    let placed = match left {
        Some(place) => {
            let frame = place.on(area);
            points(NSWindow::contentRectForFrameRect_styleMask(
                NSRect::new(
                    NSPoint::new(frame.left.into(), frame.top.into()),
                    NSSize::new(frame.width.into(), frame.height.into()),
                ),
                style,
                mtm,
            ))
        }
        None => area.centered(1280, 720),
    };
    // The remembered one even while that is not connected, so opening elsewhere meanwhile does
    // not replace it.
    let left_on = places
        .get(0)
        .map_or(opens_on, |place| place.monitor.clone());
    // Relative to the display's origin, as the initializer takes it with a display. Given only
    // global coordinates, AppKit moves a new window onto the main display, and full screen then
    // takes that one.
    let origin = screen.screen.frame().origin;
    let frame = NSRect::new(
        NSPoint::new(
            f64::from(placed.left) - origin.x,
            f64::from(placed.top) - origin.y,
        ),
        NSSize::new(placed.width.into(), placed.height.into()),
    );
    // SAFETY: a standard titled window, kept by this function rather than released on close.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer_screen(
            NSWindow::alloc(mtm),
            frame,
            style,
            NSBackingStoreType::Buffered,
            false,
            Some(&screen.screen),
        )
    };
    // SAFETY: the window stays retained here, so closing must not release it again.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str(&format!(
        "{} (DeskStream)",
        session.host_name
    )));
    window.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenPrimary);
    window.setAcceptsMouseMovedEvents(true);
    let scale = window.backingScaleFactor();

    let video = CAMetalLayer::new();
    video.setDevice(Some(&converter.device));
    video.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    video.setFramebufferOnly(true);
    // Present as soon as a frame is drawn rather than at the next refresh, unless asked.
    video.setDisplaySyncEnabled(view.settings.vsync);
    video.setContentsScale(scale);
    video.setOpaque(true);
    video.setBackgroundColor(Some(&CGColor::new_generic_gray(0.0, 1.0)));
    // Sublayers from the top left; the video's own contents keep their orientation.
    video.setGeometryFlipped(true);
    let overlays: Vec<_> = (0..OVERLAY_LAYERS).map(|_| overlay_layer()).collect();
    for overlay in &overlays {
        video.addSublayer(overlay);
    }
    let refreshed = Arc::new(Refreshed::new(view.settings.vsync));
    let content = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
    let view_object = SessionView::new(mtm, content, Arc::clone(&refreshed));
    view_object.setLayer(Some(&video));
    view_object.setWantsLayer(true);
    window.setContentView(Some(&view_object));
    window.setDelegate(Some(ProtocolObject::from_ref(&*view_object)));
    *view_object.ivars().state.borrow_mut() = Some(State {
        controls: Window::new(
            Arc::clone(&shared),
            &view.settings,
            session.input.clone(),
            session,
            sound.clone(),
            data.clone(),
        ),
        host_pointer: session.cursor.clone(),
        cursor: invisible_cursor(),
        pointer_scale: 0.0,
        displays: session.displays.clone(),
        stream: session.stream.clone(),
        places,
        left_on,
        moved: false,
        windowed: None,
    });
    // Says when the pointer leaves the view, which the menu's button fades on.
    // SAFETY: the view owns the area and outlives it; no user info is given.
    let tracking = unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            NSRect::ZERO,
            NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect,
            Some(&view_object),
            None,
        )
    };
    view_object.addTrackingArea(&tracking);
    shared.set_window(view_object.pixel_size(), scale as f32);

    let bound_window = Arc::new(MainThreadBound::new(window.clone(), mtm));
    let bound_view = Arc::new(MainThreadBound::new(view_object.clone(), mtm));
    let ending = Ending::default();
    let close = {
        let window = Arc::clone(&bound_window);
        move || close_later(&window)
    };
    let end = ending.on_failure(close.clone());
    let layers = Layers {
        video: video.clone(),
        overlays: Arc::new(MainThreadBound::new(overlays, mtm)),
        refresh_hz: screen.refresh_hz,
        refreshed,
    };
    let renderer = render::spawn(
        move |codec| Ok(MacPipeline::new(converter, layers, codec)),
        runtime.handle().clone(),
        feed,
        Arc::clone(&shared),
        {
            let view = Arc::clone(&bound_view);
            move || {
                let view = Arc::clone(&view);
                DispatchQueue::main().exec_async(move || {
                    if let Some(mtm) = MainThreadMarker::new() {
                        view.get(mtm).update_pointer();
                    }
                });
            }
        },
        end.clone(),
    )
    .context("could not start the render thread")?;
    let pointer_changes = {
        let mut changes = session.cursor.clone();
        let view = Arc::clone(&bound_view);
        runtime.spawn(async move {
            while changes.changed().await.is_ok() {
                let view = Arc::clone(&view);
                DispatchQueue::main().exec_async(move || {
                    if let Some(mtm) = MainThreadMarker::new() {
                        view.get(mtm).update_pointer();
                    }
                });
            }
        })
    };
    let mut tasks = ending.watch(runtime, &view, close)?;
    tasks.push(pointer_changes);

    let keys = {
        let view = view_object.clone();
        RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
            // SAFETY: the event is alive for the handler's call.
            let event_ref = unsafe { event.as_ref() };
            if !view.has_keyboard() {
                return event.as_ptr();
            }
            let keycode = event_ref.keyCode();
            match event_ref.r#type() {
                NSEventType::KeyDown => view.key(keycode, true),
                NSEventType::KeyUp => view.key(keycode, false),
                NSEventType::FlagsChanged => {
                    view.flags_changed(keycode, event_ref.modifierFlags().0 as u64);
                }
                _ => return event.as_ptr(),
            }
            ptr::null_mut()
        })
    };
    // SAFETY: the handler runs on the main thread while the monitor is installed, and the monitor
    // is removed below before the view goes.
    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(
            NSEventMask::KeyDown | NSEventMask::KeyUp | NSEventMask::FlagsChanged,
            &keys,
        )
    };
    // Follows the window to whichever display it is on. The common modes keep it running while
    // a window is dragged or resized.
    // SAFETY: the view implements the selector, taking the link.
    let display_link = unsafe {
        view_object.displayLinkWithTarget_selector(&view_object, sel!(displayRefreshed:))
    };
    // SAFETY: the main thread's run loop, which runs while the window is open.
    unsafe {
        display_link.addToRunLoop_forMode(&NSRunLoop::currentRunLoop(), NSRunLoopCommonModes)
    };
    let notifications = NSNotificationCenter::defaultCenter();
    // SAFETY: the view implements the selector, taking the notification, and is removed below.
    unsafe {
        notifications.addObserver_selector_name_object(
            &view_object,
            sel!(displaysChanged:),
            Some(NSApplicationDidChangeScreenParametersNotification),
            None,
        );
    }
    let tap = Tap::install(&view_object);
    if tap.is_none() {
        eprintln!(
            "System shortcuts such as Command+Tab stay with this Mac. To send them to the host, \
             allow DeskStream in System Settings > Privacy & Security > Accessibility."
        );
    }

    ending.run(runtime, session, &shared, end, || {
        window.makeKeyAndOrderFront(None);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        window.makeFirstResponder(Some(&view_object));
        if fullscreen {
            window.toggleFullScreen(None);
        }
        view_object.resized();
        app.run();
    });
    drop(tap);
    // The link keeps the view as its target until invalidated.
    display_link.invalidate();
    // SAFETY: the view was added above.
    unsafe { notifications.removeObserver(&view_object) };
    view_object.cancel_settling();
    if let Some(monitor) = monitor {
        // SAFETY: the monitor was installed above and is removed once.
        unsafe { NSEvent::removeMonitor(&monitor) };
    }
    // An aborted task drops its future on a runtime thread. Waiting for that keeps the last
    // reference to each MainThreadBound here, so none is dropped where it would wait for this
    // thread.
    runtime.block_on(async {
        for task in tasks {
            task.abort();
            // Cancelled, or a panic its hook already printed.
            let _ = task.await;
        }
    });
    let renderer = crate::main_thread::join(mtm, renderer);
    view_object.ivars().state.borrow_mut().take();
    window.setDelegate(None);
    Ok(ending.finish(session, sound.as_ref(), renderer))
}
