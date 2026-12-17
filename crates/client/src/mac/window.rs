//! The session window: an AppKit window on the main thread showing the host's screen through a
//! CAMetalLayer, sending keyboard and mouse to the host. Keys come from a local event monitor,
//! which sees Command shortcuts before the menu would and key releases AppKit drops while Command
//! is down; with Accessibility granted, an event tap takes them first, system shortcuts such as
//! Command+Tab included, while the window is in front. The host's pointer is this window's
//! cursor, so it moves without waiting for the network.

use std::cell::RefCell;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, MainThreadBound};
use macstream_net::client::{ClientSession, InputSender};
use macstream_proto::control::{CursorImage, Os};
use macstream_proto::input::{InputEvent, MouseButton};
use macstream_proto::keys::{CAPS_LOCK, usage_from_mac_keycode};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBitmapFormat,
    NSBitmapImageRep, NSCursor, NSDeviceRGBColorSpace, NSEvent, NSEventMask, NSEventModifierFlags,
    NSEventType, NSImage, NSScreen, NSWindow, NSWindowCollectionBehavior, NSWindowDelegate,
    NSWindowStyleMask,
};
use objc2_core_graphics::CGColor;
use objc2_foundation::{
    NSNotification, NSObjectProtocol, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize,
    NSString,
};
use objc2_metal::{MTLDevice, MTLPixelFormat};
use objc2_quartz_core::{CADisplayLink, CAMetalLayer};
use tokio::sync::watch;
use tracing::debug;

use super::render::{Layers, MacPipeline, Refreshed, overlay_layer};
use super::tap::Tap;
use crate::geometry::{Rect, letterbox, nearest, normalize};
use crate::held::{Held, KeyUse, Shortcut};
use crate::keymap::{FlagChange, from_mac_flags, mac_key_for};
use crate::render::{self, Feed, Shared};
use crate::session::Screen;
use crate::wheel::Wheel;
use crate::{Ended, View};

/// The display the window opens on: the one under the pointer, where the user is.
pub struct SessionScreen {
    screen: Retained<NSScreen>,
    pub size: Screen,
    refresh_hz: Option<f64>,
}

pub fn pointer_screen(mtm: MainThreadMarker) -> Result<SessionScreen> {
    let screens = NSScreen::screens(mtm).to_vec();
    let displays: Vec<Rect> = screens
        .iter()
        .map(|screen| points(screen.frame()))
        .collect();
    let pointer = NSEvent::mouseLocation();
    let screen = nearest(
        &displays,
        pointer.x.floor() as i32,
        pointer.y.floor() as i32,
    )
    .map(|index| screens[index].clone())
    .or_else(|| NSScreen::mainScreen(mtm))
    .context("macOS reports no display")?;
    let scale = screen.backingScaleFactor();
    let size = screen.frame().size;
    let fps = screen.maximumFramesPerSecond();
    Ok(SessionScreen {
        size: Screen {
            width: (size.width * scale).round() as u32,
            height: (size.height * scale).round() as u32,
            refresh: u32::try_from(fps).unwrap_or(60),
        },
        refresh_hz: (fps > 0).then_some(fps as f64),
        screen,
    })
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

struct State {
    input: InputSender,
    host_os: Os,
    shared: Arc<Shared>,
    held: Held,
    last_pointer: Option<(u16, u16)>,
    wheel: Wheel,
    host_pointer: watch::Receiver<Option<CursorImage>>,
    /// The host's pointer at `pointer_scale` window pixels per video pixel.
    cursor: Retained<NSCursor>,
    pointer_scale: f64,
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
    #[name = "MacstreamSessionView"]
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

        // The display link's callback, on each refresh of the window's display.
        #[unsafe(method(displayRefreshed:))]
        fn display_refreshed(&self, link: &CADisplayLink) {
            self.ivars()
                .refreshed
                .record(link.timestamp(), link.targetTimestamp());
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            let cursor = self.with_state(|state| state.cursor.clone());
            if let Some(cursor) = cursor {
                self.addCursorRect_cursor(self.video_points(), &cursor);
            }
        }
    }

    unsafe impl NSObjectProtocol for SessionView {}

    unsafe impl NSWindowDelegate for SessionView {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            self.release_all();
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
            self.release_all();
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
        self.with_state(|state| {
            let (window, video) = (state.shared.window_size(), state.shared.video_size());
            letterbox(window.0, window.1, video.0, video.1)
        })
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

    /// The event's position on the host's screen.
    fn position(&self, event: &NSEvent) -> (u16, u16) {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        let scale = self.scale();
        normalize(
            self.video_rect(),
            (point.x * scale).floor() as i32,
            (point.y * scale).floor() as i32,
        )
    }

    fn moved(&self, event: &NSEvent) {
        let position = self.position(event);
        self.with_state(|state| {
            if state.last_pointer != Some(position) {
                state.last_pointer = Some(position);
                state.input.send(InputEvent::PointerMove {
                    x: position.0,
                    y: position.1,
                });
            }
        });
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
        let (x, y) = self.position(event);
        self.with_state(|state| {
            state.input.send(InputEvent::Button {
                button: which,
                down,
                x,
                y,
            });
            // AppKit keeps sending a drag to this view outside the window, so the answer is only
            // kept for the record.
            state.held.button(which, down);
        });
    }

    fn scrolled(&self, event: &NSEvent) {
        let precise = event.hasPreciseScrollingDeltas();
        let (dx, dy) = (event.scrollingDeltaX(), event.scrollingDeltaY());
        self.with_state(|state| {
            if let Some((dx, dy)) = state.wheel.scroll(dx, dy, precise) {
                state.input.send(InputEvent::Scroll { dx, dy });
            }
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

    /// Sends a key to the host, or acts on the client's own shortcut. Shortcuts are recognized
    /// on the keys pressed, before Command and Control swap for a Windows host.
    fn usage(&self, usage: u16, down: bool) {
        let shortcut = self
            .with_state(|state| match state.held.key(usage, down) {
                KeyUse::Host => {
                    state.input.send(InputEvent::Key {
                        usage: mac_key_for(state.host_os, usage),
                        down,
                    });
                    None
                }
                KeyUse::Shortcut(shortcut) => Some(shortcut),
                KeyUse::Ignore => None,
            })
            .flatten();
        if let Some(shortcut) = shortcut {
            self.perform(shortcut);
        }
    }

    fn perform(&self, shortcut: Shortcut) {
        let window = self.window();
        match shortcut {
            Shortcut::ToggleFullscreen => {
                if let Some(window) = window {
                    window.toggleFullScreen(None);
                }
            }
            Shortcut::ToggleStats => {
                self.with_state(|state| state.shared.toggle_stats());
            }
            Shortcut::ToggleMute | Shortcut::ToggleMicrophone => {
                debug!("a Mac session has no sound to mute");
            }
            Shortcut::ToggleClipboard | Shortcut::SendFiles | Shortcut::CancelFiles => {
                debug!("a Mac session shares no clipboard");
            }
            Shortcut::NextDisplay | Shortcut::ShowDisplay(_) | Shortcut::MadeDisplay => {
                debug!("a Mac session keeps the display it started on");
            }
            Shortcut::Disconnect => {
                if let Some(window) = window {
                    window.close();
                }
            }
        }
    }

    /// Whether key events go to the host now: the window is in front and has the keyboard.
    pub fn has_keyboard(&self) -> bool {
        NSApplication::sharedApplication(self.mtm()).isActive()
            && self.window().is_some_and(|window| window.isKeyWindow())
    }

    fn release_all(&self) {
        self.with_state(|state| {
            state.input.send(InputEvent::ReleaseAll);
            state.held.clear();
            state.wheel.reset();
        });
    }

    fn resized(&self) {
        let size = self.pixel_size();
        self.with_state(|state| state.shared.set_window_size(size));
        self.update_pointer();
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
            let scale = f64::from(video.width) / f64::from(state.shared.video_size().0);
            // An error means the session ended; the last shape stays until the window closes.
            let shape_changed = state.host_pointer.has_changed().unwrap_or(false);
            if !shape_changed && scale == state.pointer_scale {
                return None;
            }
            state.pointer_scale = scale;
            let cursor = match &*state.host_pointer.borrow_and_update() {
                // Hidden, or not said yet: any pointer is in the video.
                None => invisible_cursor(),
                Some(image) => cursor(image, scale, backing).unwrap_or_else(|| {
                    eprintln!(
                        "showing an arrow for the host's {}x{} pointer",
                        image.width, image.height
                    );
                    NSCursor::arrowCursor()
                }),
            };
            state.cursor = cursor.clone();
            Some(cursor)
        });
        let Some(Some(cursor)) = changed else {
            return;
        };
        if let Some(window) = self.window() {
            window.invalidateCursorRectsForView(self);
            let inside =
                self.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
            let video = self.video_points();
            let over_video = inside.x >= video.origin.x
                && inside.x < video.origin.x + video.size.width
                && inside.y >= video.origin.y
                && inside.y < video.origin.y + video.size.height;
            if window.isKeyWindow() && over_video {
                cursor.set();
            }
        }
    }
}

/// The host's pointer as a cursor at `factor` window pixels per pointer pixel, on a display of
/// `backing` pixels per point.
fn cursor(image: &CursorImage, factor: f64, backing: f64) -> Option<Retained<NSCursor>> {
    let scaled = image.scaled(factor);
    let (width, height) = (usize::from(scaled.width), usize::from(scaled.height));
    if width == 0 || height == 0 || scaled.rgba.len() != width * height * 4 {
        return None;
    }
    // SAFETY: null planes make the rep allocate its own buffer of the size given, which is then
    // filled row by row from the image; the colour space name is a framework constant.
    let rep = unsafe {
        let rep = NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            ptr::null_mut(),
            width as isize,
            height as isize,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            NSBitmapFormat::AlphaNonpremultiplied,
            (width * 4) as isize,
            32,
        )?;
        let pixels = NonNull::new(rep.bitmapData())?;
        ptr::copy_nonoverlapping(scaled.rgba.as_ptr(), pixels.as_ptr(), scaled.rgba.len());
        rep
    };
    let points = NSSize::new(width as f64 / backing, height as f64 / backing);
    rep.setSize(points);
    let picture = NSImage::initWithSize(NSImage::alloc(), points);
    picture.addRepresentation(&rep);
    let hot = NSPoint::new(
        f64::from(scaled.hot_x) / backing,
        f64::from(scaled.hot_y) / backing,
    );
    Some(NSCursor::initWithImage_hotSpot(
        NSCursor::alloc(),
        &picture,
        hot,
    ))
}

/// A cursor that shows nothing, for when the host hides its pointer.
fn invisible_cursor() -> Retained<NSCursor> {
    let clear = CursorImage {
        width: 1,
        height: 1,
        hot_x: 0,
        hot_y: 0,
        rgba: vec![0; 4],
    };
    cursor(&clear, 1.0, 1.0).unwrap_or_else(NSCursor::arrowCursor)
}

/// How the session ended, from whichever thread learns it first.
#[derive(Clone, Default)]
struct Ending {
    reason: Arc<Mutex<Option<String>>>,
    timed_out: Arc<AtomicBool>,
}

impl Ending {
    fn reason(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    feed: Feed,
    view: View,
    screen: SessionScreen,
) -> Result<Ended> {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let stream = *feed.stream.borrow();
    let shared = Arc::new(Shared::new((stream.width, stream.height)));
    if view.settings.overlay.at_start {
        shared.toggle_stats();
    }

    let placed = points(screen.screen.visibleFrame()).centered(1280, 720);
    let frame = NSRect::new(
        NSPoint::new(placed.left.into(), placed.top.into()),
        NSSize::new(placed.width.into(), placed.height.into()),
    );
    // SAFETY: a standard titled window, kept by this function rather than released on close. Its
    // frame, in screen coordinates, puts it on the session's display.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: the window stays retained here, so closing must not release it again.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str(&format!(
        "{} (macstream)",
        session.host_name
    )));
    window.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenPrimary);
    window.setAcceptsMouseMovedEvents(true);
    let scale = window.backingScaleFactor();

    let video = CAMetalLayer::new();
    video.setDevice(Some(&device));
    video.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    video.setFramebufferOnly(true);
    // Present as soon as a frame is drawn rather than at the next refresh, unless asked.
    video.setDisplaySyncEnabled(view.settings.vsync);
    video.setContentsScale(scale);
    video.setOpaque(true);
    video.setBackgroundColor(Some(&CGColor::new_generic_gray(0.0, 1.0)));
    // Sublayers from the top left; the video's own contents keep their orientation.
    video.setGeometryFlipped(true);
    let overlay = overlay_layer(scale);
    video.addSublayer(&overlay);
    let refreshed = Arc::new(Refreshed::default());
    let content = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
    let view_object = SessionView::new(mtm, content, Arc::clone(&refreshed));
    view_object.setLayer(Some(&video));
    view_object.setWantsLayer(true);
    window.setContentView(Some(&view_object));
    window.setDelegate(Some(ProtocolObject::from_ref(&*view_object)));
    *view_object.ivars().state.borrow_mut() = Some(State {
        input: session.input.clone(),
        host_os: session.host_os,
        shared: Arc::clone(&shared),
        held: Held::default(),
        last_pointer: None,
        wheel: Wheel::default(),
        host_pointer: session.cursor.clone(),
        cursor: invisible_cursor(),
        pointer_scale: 0.0,
    });
    shared.set_window_size(view_object.pixel_size());

    let bound_window = Arc::new(MainThreadBound::new(window.clone(), mtm));
    let bound_view = Arc::new(MainThreadBound::new(view_object.clone(), mtm));
    let ending = Ending::default();
    let user_quit = Arc::new(AtomicBool::new(false));
    let end = {
        let (ending, window) = (ending.clone(), Arc::clone(&bound_window));
        move |why: String| {
            ending.reason().get_or_insert(why);
            close_later(&window);
        }
    };
    let layers = Layers {
        video: video.clone(),
        overlay: Arc::new(MainThreadBound::new(overlay, mtm)),
        refresh_hz: screen.refresh_hz,
        refreshed,
    };
    let renderer = render::spawn(
        {
            let corner = view.settings.overlay.corner;
            move |codec| MacPipeline::new(&device, layers, codec, corner)
        },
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
    let timer = view.close_after.map(|after| {
        let (timed_out, window) = (Arc::clone(&ending.timed_out), Arc::clone(&bound_window));
        runtime.spawn(async move {
            tokio::time::sleep(after).await;
            timed_out.store(true, Ordering::Release);
            close_later(&window);
        })
    });
    if view.end_with_stdin {
        let window = Arc::clone(&bound_window);
        crate::stop::on_stdin_closed(move || close_later(&window))
            .context("could not listen for the launcher's Disconnect")?;
    }
    let stop = crate::stop::on_request(runtime.handle(), end.clone());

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
    let tap = Tap::install(&view_object);
    if tap.is_none() {
        eprintln!(
            "System shortcuts such as Command+Tab stay with this Mac. To send them to the host, \
             allow macstream in System Settings > Privacy & Security > Accessibility."
        );
    }

    std::thread::scope(|scope| {
        scope.spawn(|| {
            let error = runtime.block_on(session.closed());
            if !user_quit.load(Ordering::Acquire) {
                end(error.to_string());
            }
        });
        window.makeKeyAndOrderFront(None);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        window.makeFirstResponder(Some(&view_object));
        window.toggleFullScreen(None);
        view_object.resized();
        app.run();
        if ending.reason().is_none() {
            user_quit.store(true, Ordering::Release);
        }
        session.close();
        shared.quit();
    });
    drop(tap);
    // The link keeps the view as its target until invalidated.
    display_link.invalidate();
    if let Some(monitor) = monitor {
        // SAFETY: the monitor was installed above and is removed once.
        unsafe { NSEvent::removeMonitor(&monitor) };
    }
    // An aborted task drops its future on a runtime thread. Waiting for that keeps the last
    // reference to each MainThreadBound here, so none is dropped where it would wait for this
    // thread.
    runtime.block_on(async {
        for task in [Some(pointer_changes), timer, Some(stop)]
            .into_iter()
            .flatten()
        {
            task.abort();
            // Cancelled, or a panic its hook already printed.
            let _ = task.await;
        }
    });
    // A panicked render thread already lost its frame; the session is over either way.
    let summary = crate::main_thread::join(mtm, renderer).ok();
    view_object.ivars().state.borrow_mut().take();
    window.setDelegate(None);
    let reason = ending.reason().take();
    Ok(Ended {
        reason,
        summary,
        timed_out: ending.timed_out.load(Ordering::Acquire),
        stream: *session.stream.borrow(),
    })
}
