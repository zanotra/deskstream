//! AppKit owns the main loop. Only the wake signal crosses threads.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use block2::RcBlock;
use deskstream_launcher::{
    chrome::Bar,
    ui::{InputEvent, Key},
};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class,
    msg_send, sel,
};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationTerminateReply, NSBackingStoreType, NSCursor, NSEvent, NSEventModifierFlags,
    NSEventType, NSImage, NSMenu, NSMenuItem, NSPasteboard, NSPasteboardTypeString, NSResponder,
    NSStatusBar, NSStatusItem, NSToolbar, NSTrackingArea, NSTrackingAreaOptions,
    NSVariableStatusItemLength, NSView, NSWindow, NSWindowCollectionBehavior, NSWindowDelegate,
    NSWindowOcclusionState, NSWindowStyleMask, NSWindowTitleVisibility, NSWindowToolbarStyle,
};
use objc2_core_foundation::{CFData, CFRetained, CFType};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, kCGColorSpaceSRGB,
};
use objc2_foundation::{
    NSArray, NSKeyValueObservingOptions, NSNotification, NSObject,
    NSObjectNSKeyValueObserverRegistration, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
    NSTimer, ns_string,
};
use objc2_quartz_core::{CALayer, CATransaction};

use super::{CursorKind, PlatformControl, PlatformEvent, PlatformProxy, TimerKind, TrayState};

// A wake is already guaranteed at startup. Leave work posted before run in App's inbox.
static WAKE_PENDING: AtomicBool = AtomicBool::new(true);

pub fn proxy() -> PlatformProxy {
    PlatformProxy(Arc::new(|| {
        if !WAKE_PENDING.swap(true, Ordering::AcqRel) {
            DispatchQueue::main().exec_async(|| {
                WAKE_PENDING.store(false, Ordering::Release);
                dispatch(PlatformEvent::Wake);
            });
        }
    }))
}

type Handler = Box<dyn FnMut(PlatformEvent)>;

thread_local! {
    static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) };
    static EVENTS: RefCell<VecDeque<PlatformEvent>> = const { RefCell::new(VecDeque::new()) };
    static REDRAW_PENDING: Cell<bool> = const { Cell::new(false) };
    // Defer NSWindow destruction past the active AppKit callback stack.
    static CLOSING: RefCell<Vec<Window>> = const { RefCell::new(Vec::new()) };
}

fn dispatch(event: PlatformEvent) {
    enqueue([event]);
}

fn enqueue(events: impl IntoIterator<Item = PlatformEvent>) {
    EVENTS.with_borrow_mut(|queue| queue.extend(events));
    HANDLER.with(|slot| {
        // A synchronous delegate call finds the handler borrowed. The outer call
        // drains its events once the current command has finished.
        let Ok(mut handler) = slot.try_borrow_mut() else {
            return;
        };
        if let Some(handler) = handler.as_mut() {
            while let Some(event) = EVENTS.with_borrow_mut(VecDeque::pop_front) {
                handler(event);
            }
        }
    });
}

pub fn run(
    initial_light: bool,
    mut handler: impl FnMut(PlatformEvent, &mut dyn PlatformControl) + 'static,
) -> Result<()> {
    let mtm = MainThreadMarker::new().context("the launcher requires the macOS main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    // Bundled launches with LSUIElement=true already start in Accessory mode, where
    // setActivationPolicy(Accessory) returns false.
    if app.activationPolicy() != NSApplicationActivationPolicy::Accessory
        && !app.setActivationPolicy(NSApplicationActivationPolicy::Accessory)
    {
        tracing::warn!("could not start DeskStream in menu bar mode");
    }
    let delegate = Controller::new(mtm, initial_light);
    let mut shell = Shell {
        app: app.clone(),
        controller: delegate.clone(),
        item: status_item(mtm)?,
        tray: None,
        window: None,
        timers: HashMap::new(),
        quitting: false,
    };
    HANDLER.replace(Some(Box::new(move |event| {
        if !shell.quitting {
            handler(event, &mut shell);
        }
    })));
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    let path = ns_string!("effectiveAppearance");
    // SAFETY: Controller implements the KVO callback and remains alive through removal.
    unsafe {
        app.addObserver_forKeyPath_options_context(
            &delegate,
            path,
            NSKeyValueObservingOptions::empty(),
            std::ptr::null_mut(),
        );
    }
    app.run();
    WAKE_PENDING.store(true, Ordering::Release);
    // SAFETY: matches the sole registration above.
    unsafe { app.removeObserver_forKeyPath(&delegate, path) };
    app.setDelegate(None);
    drop(HANDLER.take());
    CLOSING.with_borrow_mut(Vec::clear);
    EVENTS.with_borrow_mut(VecDeque::clear);
    Ok(())
}

struct Shell {
    app: Retained<NSApplication>,
    controller: Retained<Controller>,
    item: Retained<NSStatusItem>,
    tray: Option<TrayState>,
    window: Option<Window>,
    timers: HashMap<TimerKind, Retained<NSTimer>>,
    quitting: bool,
}

impl Drop for Shell {
    fn drop(&mut self) {
        for timer in self.timers.values() {
            timer.invalidate();
        }
        self.close_window();
        self.item.setMenu(None);
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

struct Appearance {
    light: Cell<bool>,
    started: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements. All callbacks run on the main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DeskstreamLauncherController"]
    #[ivars = Appearance]
    struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSApplicationDelegate for Controller {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn launched(&self, _: &NSNotification) {
            let light = self.system_light();
            self.ivars().light.set(light);
            self.ivars().started.set(true);
            WAKE_PENDING.store(false, Ordering::Release);
            enqueue([PlatformEvent::SystemThemeChanged(light), PlatformEvent::Wake]);
        }

        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _: &NSApplication) -> NSApplicationTerminateReply {
            // Dock Quit must respect a busy session and let run return for cleanup.
            dispatch(PlatformEvent::TrayQuit);
            NSApplicationTerminateReply::TerminateCancel
        }

        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn reopen(&self, _: &NSApplication, _: bool) -> bool {
            dispatch(PlatformEvent::TrayOpen);
            false
        }
    }

    impl Controller {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn appearance_changed(
            &self,
            _: Option<&NSString>,
            _: Option<&AnyObject>,
            _: Option<&AnyObject>,
            _: *mut c_void,
        ) {
            if self.ivars().started.get() {
                let light = self.system_light();
                if self.ivars().light.replace(light) != light {
                    dispatch(PlatformEvent::SystemThemeChanged(light));
                }
            }
        }

        #[unsafe(method(openLauncher:))]
        fn open(&self, _: &NSMenuItem) {
            dispatch(PlatformEvent::TrayOpen);
        }

        #[unsafe(method(openHost:))]
        fn open_host(&self, _: &NSMenuItem) {
            dispatch(PlatformEvent::TrayOpenHost);
        }

        #[unsafe(method(pairHost:))]
        fn pair(&self, _: &NSMenuItem) {
            dispatch(PlatformEvent::TrayPairHost);
        }

        #[unsafe(method(actOnHost:))]
        fn act(&self, item: &NSMenuItem) {
            dispatch(PlatformEvent::TrayAct(item.tag() as usize));
        }

        #[unsafe(method(quitLauncher:))]
        fn quit(&self, _: &NSMenuItem) {
            dispatch(PlatformEvent::TrayQuit);
        }
    }
);

impl Controller {
    fn new(mtm: MainThreadMarker, initial_light: bool) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Appearance {
            light: Cell::new(initial_light),
            started: Cell::new(false),
        });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }

    fn system_light(&self) -> bool {
        let appearance = NSApplication::sharedApplication(self.mtm()).effectiveAppearance();
        // SAFETY: AppKit's two standard appearance names.
        let (light, dark) = unsafe { (NSAppearanceNameAqua, NSAppearanceNameDarkAqua) };
        appearance
            .bestMatchFromAppearancesWithNames(&NSArray::from_slice(&[light, dark]))
            .map_or(self.ivars().light.get(), |name| &*name == light)
    }

    fn menu(&self, state: &TrayState) -> Retained<NSMenu> {
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        let add = |title: &str, action: Sel, enabled: bool| {
            // SAFETY: each selector below names a Controller method taking the menu item.
            let item = unsafe {
                let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(action),
                    ns_string!(""),
                );
                item.setTarget(Some(self));
                item
            };
            item.setEnabled(enabled);
            menu.addItem(&item);
            item
        };
        let separator = || menu.addItem(&NSMenuItem::separatorItem(mtm));
        add("Open DeskStream", sel!(openLauncher:), true);
        if !state.host_status.is_empty() {
            separator();
            add(&state.host_status, sel!(openHost:), true);
            add("Pair a device…", sel!(pairHost:), state.host_running);
        }
        if !state.hosts.is_empty() {
            separator();
            for (index, host) in state.hosts.iter().enumerate() {
                add(&host.title, sel!(actOnHost:), host.enabled).setTag(index as isize);
            }
        }
        separator();
        let quit = if state.busy {
            "Quit (end the session first)"
        } else {
            "Quit"
        };
        add(quit, sel!(quitLauncher:), !state.busy);
        menu
    }
}

fn status_item(mtm: MainThreadMarker) -> Result<Retained<NSStatusItem>> {
    let pixels = include_bytes!(concat!(env!("OUT_DIR"), "/menu-template.rgba"));
    let bitmap = bitmap(pixels, 36, 36).context("could not create the DeskStream menu image")?;
    let image = NSImage::initWithCGImage_size(NSImage::alloc(), &bitmap, NSSize::new(18., 18.));
    image.setTemplate(true);
    image.setAccessibilityDescription(Some(ns_string!("DeskStream")));
    let bar = NSStatusBar::systemStatusBar();
    let item = bar.statusItemWithLength(NSVariableStatusItemLength);
    let Some(button) = item.button(mtm) else {
        bar.removeStatusItem(&item);
        anyhow::bail!("could not create the DeskStream menu button");
    };
    button.setImage(Some(&image));
    button.setToolTip(Some(ns_string!("DeskStream")));
    Ok(item)
}

fn bitmap(pixels: &[u8], width: u32, height: u32) -> Option<CFRetained<CGImage>> {
    let stride = width as usize * 4;
    if stride.checked_mul(height as usize)? != pixels.len() {
        return None;
    }
    // SAFETY: CoreGraphics defines the sRGB name.
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    let provider = CGDataProvider::with_cf_data(Some(&CFData::from_bytes(pixels)))?;
    // SAFETY: the provider owns a copy of the checked RGBA rows. No decode array is needed.
    unsafe {
        CGImage::new(
            width as usize,
            height as usize,
            8,
            32,
            stride,
            Some(&space),
            CGBitmapInfo(
                CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
            ),
            Some(&provider),
            std::ptr::null(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }
}

struct Window {
    native: Retained<NSWindow>,
    view: Retained<LauncherView>,
    tracking: Retained<NSTrackingArea>,
    layer: Retained<CALayer>,
    detached: Cell<bool>,
}

impl Window {
    fn new(mtm: MainThreadMarker, size: (f32, f32), min_size: (f32, f32), light: bool) -> Self {
        let frame = NSRect::new(NSPoint::ZERO, NSSize::new(size.0.into(), size.1.into()));
        // The view fills the window and paints the title bar, under the system's own buttons.
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable
            | NSWindowStyleMask::FullSizeContentView;
        // SAFETY: NSWindow's designated initializer. Rust owns the window through close.
        let native = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: closing must not release our retained reference.
        unsafe { native.setReleasedWhenClosed(false) };
        native.setTitle(ns_string!("DeskStream"));
        native.setMinSize(NSSize::new(min_size.0.into(), min_size.1.into()));
        native.setTitlebarAppearsTransparent(true);
        native.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        // An empty toolbar makes the title bar as tall as the one painted, which centres the
        // system's buttons in it.
        native.setToolbar(Some(&NSToolbar::new(mtm)));
        native.setToolbarStyle(NSWindowToolbarStyle::UnifiedCompact);
        // One column of cards gains nothing from a whole screen, so the green button zooms.
        native.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenNone);
        native.setAcceptsMouseMovedEvents(true);
        native.center();

        let this = LauncherView::alloc(mtm).set_ivars(Cell::new(None));
        // SAFETY: NSView's designated initializer.
        let view: Retained<LauncherView> = unsafe { msg_send![super(this), initWithFrame: frame] };
        let layer = CALayer::new();
        // Supply the layer first so AppKit leaves our image in place across exposes.
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        native.setContentView(Some(&view));
        native.setDelegate(Some(ProtocolObject::from_ref(&*view)));
        native.makeFirstResponder(Some(&view));

        // SAFETY: the view owns the area, removed before its owner is released.
        let tracking = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::ZERO,
                NSTrackingAreaOptions::MouseEnteredAndExited
                    | NSTrackingAreaOptions::MouseMoved
                    | NSTrackingAreaOptions::ActiveAlways
                    | NSTrackingAreaOptions::InVisibleRect,
                Some(&view),
                None,
            )
        };
        view.addTrackingArea(&tracking);
        let window = Self {
            native,
            view,
            tracking,
            layer,
            detached: Cell::new(false),
        };
        window.theme(light);
        window
    }

    fn theme(&self, light: bool) {
        // SAFETY: AppKit defines both appearance names.
        let name = unsafe {
            if light {
                NSAppearanceNameAqua
            } else {
                NSAppearanceNameDarkAqua
            }
        };
        self.native
            .setAppearance(NSAppearance::appearanceNamed(name).as_deref());
    }

    fn contents(&self, image: Option<&CGImage>) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.layer
            .setContentsScale(self.native.backingScaleFactor());
        // SAFETY: CALayer retains the CGImage until replacement or clearing.
        unsafe {
            self.layer.setContents(image.map(|image| {
                let contents: &CFType = image;
                contents.as_ref()
            }))
        };
        CATransaction::commit();
    }
    fn detach(&self) {
        if self.detached.replace(true) {
            return;
        }
        self.native.setDelegate(None);
        self.view.removeTrackingArea(&self.tracking);
        self.view.ivars().set(None);
        self.contents(None);
        self.native.orderOut(None);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.detach();
        self.native.close();
        self.native.setContentView(None);
        self.view.setWantsLayer(false);
        self.view.setLayer(None);
    }
}

define_class!(
    // SAFETY: NSView permits responder overrides. The window holds its content view
    // and unregisters the delegate and tracking area before releasing it.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DeskstreamLauncherView"]
    #[ivars = Cell<Option<Retained<NSEvent>>>]
    struct LauncherView;

    unsafe impl NSObjectProtocol for LauncherView {}

    unsafe impl NSWindowDelegate for LauncherView {
        #[unsafe(method(windowShouldClose:))]
        fn should_close(&self, _: &NSWindow) -> bool {
            dispatch(PlatformEvent::WindowCloseRequested);
            false
        }

        #[unsafe(method(windowDidResize:))]
        fn resized(&self, _: &NSNotification) { self.resize(); }

        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn changed_scale(&self, _: &NSNotification) { self.resize(); }

        #[unsafe(method(windowDidBecomeKey:))]
        fn focused(&self, _: &NSNotification) { dispatch(PlatformEvent::WindowFocused(true)); }

        #[unsafe(method(windowDidResignKey:))]
        fn unfocused(&self, _: &NSNotification) { dispatch(PlatformEvent::WindowFocused(false)); }

        #[unsafe(method(windowDidMiniaturize:))]
        fn minimized(&self, _: &NSNotification) { dispatch(PlatformEvent::WindowMinimized(true)); }

        #[unsafe(method(windowDidDeminiaturize:))]
        fn restored(&self, _: &NSNotification) { dispatch(PlatformEvent::WindowMinimized(false)); }

        #[unsafe(method(windowDidChangeOcclusionState:))]
        fn occlusion_changed(&self, _: &NSNotification) {
            if let Some(window) = self.window() {
                let visible = window.occlusionState().contains(NSWindowOcclusionState::Visible);
                dispatch(PlatformEvent::WindowOccluded(!visible));
            }
        }
    }

    impl LauncherView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool { true }

        #[unsafe(method(mouseEntered:))]
        fn entered(&self, event: &NSEvent) { self.moved(event); }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) { self.moved(event); }

        #[unsafe(method(mouseDragged:))]
        fn dragged(&self, event: &NSEvent) { self.moved(event); }

        #[unsafe(method(mouseExited:))]
        fn exited(&self, _: &NSEvent) { input(InputEvent::PointerExited); }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.ivars().set(Some(event.retain()));
            let (x, y) = self.point(event);
            // The second press replaces PointerDown so it cannot arm a new control.
            input(if event.clickCount() == 2 {
                InputEvent::PointerDoubleClick { x, y }
            } else {
                InputEvent::PointerDown { x, y }
            });
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.ivars().set(None);
            let (x, y) = self.point(event);
            input(InputEvent::PointerUp { x, y });
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll(&self, event: &NSEvent) {
            // AppKit reports content movement. The UI wants page offset in points.
            let line = if event.hasPreciseScrollingDeltas() { 1. } else { 16. };
            input(InputEvent::Scroll { delta_y: -event.scrollingDeltaY() as f32 * line });
        }

        #[unsafe(method(performKeyEquivalent:))]
        fn shortcut(&self, event: &NSEvent) -> bool {
            self.command(event)
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            self.keyboard(event);
        }
    }
);

fn key(code: u16) -> Option<Key> {
    Some(match code {
        36 | 76 => Key::Enter,
        48 => Key::Tab,
        49 => Key::Space,
        51 => Key::Backspace,
        53 => Key::Escape,
        115 => Key::Home,
        117 => Key::Delete,
        119 => Key::End,
        123 => Key::Left,
        124 => Key::Right,
        _ => return None,
    })
}

fn input(event: InputEvent) {
    dispatch(PlatformEvent::Input(event));
}

impl LauncherView {
    fn command(&self, event: &NSEvent) -> bool {
        let flags = event.modifierFlags();
        if !flags.contains(NSEventModifierFlags::Command)
            || flags.intersects(NSEventModifierFlags::Control | NSEventModifierFlags::Option)
        {
            return false;
        }
        // Use the active layout. The physical Q key is A on an AZERTY keyboard.
        let Some(chars) = event.charactersIgnoringModifiers() else {
            return false;
        };
        let edit = |key| {
            input(InputEvent::KeyDown {
                key,
                shift: flags.contains(NSEventModifierFlags::Shift),
                command: true,
            })
        };
        match chars.to_string().as_str() {
            "q" | "Q" => dispatch(PlatformEvent::TrayQuit),
            "w" | "W" => dispatch(PlatformEvent::WindowCloseRequested),
            "m" | "M" => {
                if let Some(window) = self.window() {
                    window.miniaturize(None);
                }
            }
            "a" | "A" => edit(Key::A),
            "x" | "X" => edit(Key::X),
            "c" | "C" => edit(Key::C),
            "v" | "V" => edit(Key::V),
            _ => return false,
        }
        true
    }

    fn keyboard(&self, event: &NSEvent) {
        if self.command(event) {
            return;
        }
        let flags = event.modifierFlags();
        let command = flags.contains(NSEventModifierFlags::Command);
        let shift = flags.contains(NSEventModifierFlags::Shift);
        if let Some(key) = key(event.keyCode())
            && !(event.isARepeat() && matches!(key, Key::Enter | Key::Space))
        {
            input(InputEvent::KeyDown {
                key,
                shift,
                command,
            });
        }
        if !command
            && !flags.contains(NSEventModifierFlags::Control)
            && let Some(chars) = event.characters()
        {
            let text = chars.to_string();
            // AppKit encodes function and arrow keys as private-use characters.
            if !text.is_empty()
                && text
                    .chars()
                    .all(|c| !c.is_control() && !('\u{f700}'..='\u{f8ff}').contains(&c))
            {
                input(InputEvent::TextInput(text));
            }
        }
    }

    fn point(&self, event: &NSEvent) -> (f32, f32) {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        (point.x as f32, (self.bounds().size.height - point.y) as f32)
    }

    fn moved(&self, event: &NSEvent) {
        let (x, y) = self.point(event);
        input(InputEvent::PointerMoved { x, y });
    }

    fn resize(&self) {
        if let Some(window) = self.window() {
            let size = self.convertRectToBacking(self.bounds()).size;
            enqueue([
                PlatformEvent::WindowResized {
                    width_px: size.width.round() as u32,
                    height_px: size.height.round() as u32,
                    scale: window.backingScaleFactor() as f32,
                },
                PlatformEvent::Redraw,
            ]);
        }
    }
}

impl PlatformControl for Shell {
    fn open_window(&mut self, size: (f32, f32), min_size: (f32, f32), light_theme: bool) {
        if self.app.activationPolicy() != NSApplicationActivationPolicy::Regular
            && !self
                .app
                .setActivationPolicy(NSApplicationActivationPolicy::Regular)
        {
            tracing::warn!("could not bring DeskStream into the Dock");
        }
        let window = Window::new(self.app.mtm(), size, min_size, light_theme);
        window.view.resize();
        self.window = Some(window);
        self.focus_window();
    }

    fn close_window(&mut self) {
        if let Some(window) = self.window.take() {
            window.detach();
            CLOSING.with_borrow_mut(|closing| closing.push(window));
            DispatchQueue::main().exec_async(|| {
                CLOSING.with_borrow_mut(Vec::clear);
            });
            REDRAW_PENDING.set(false);
            if self.app.activationPolicy() != NSApplicationActivationPolicy::Accessory
                && !self
                    .app
                    .setActivationPolicy(NSApplicationActivationPolicy::Accessory)
            {
                tracing::warn!("could not return DeskStream to menu bar mode");
            }
        }
    }

    fn minimize_window(&mut self) {
        if let Some(window) = &self.window {
            window.native.miniaturize(None);
        }
    }

    fn focus_window(&mut self) {
        if let Some(window) = &self.window {
            if window.native.isMiniaturized() {
                window.native.deminiaturize(None);
            }
            window.native.makeKeyAndOrderFront(None);
            #[allow(deprecated)]
            self.app.activateIgnoringOtherApps(true);
        }
    }

    fn start_window_drag(&mut self) {
        if let Some(window) = &self.window
            && let Some(event) = window.view.ivars().take()
        {
            window.native.performWindowDragWithEvent(&event);
        }
    }

    fn set_window_theme(&mut self, light: bool) {
        if let Some(window) = &self.window {
            window.theme(light);
        }
    }

    fn set_cursor(&mut self, cursor: CursorKind) {
        match cursor {
            CursorKind::Default => NSCursor::arrowCursor(),
            CursorKind::Pointer => NSCursor::pointingHandCursor(),
            CursorKind::Text => NSCursor::IBeamCursor(),
        }
        .set();
    }

    // The view hit-tests the title bar and asks for a drag on mouse down.
    fn set_bar(&mut self, _bar: Bar) {}

    fn request_redraw(&mut self) {
        // Resize already queues a synchronous redraw after the new dimensions.
        if self.window.is_some()
            && !EVENTS.with_borrow(|queue| queue.iter().any(|e| matches!(e, PlatformEvent::Redraw)))
            && !REDRAW_PENDING.replace(true)
        {
            DispatchQueue::main().exec_async(|| {
                if REDRAW_PENDING.replace(false) {
                    dispatch(PlatformEvent::Redraw);
                }
            });
        }
    }

    fn present(&mut self, pixels: &[u8], width_px: u32, height_px: u32) {
        let Some(window) = &self.window else { return };
        if let Some(image) = bitmap(pixels, width_px, height_px) {
            window.contents(Some(&image));
        } else {
            tracing::error!(width_px, height_px, "could not create the launcher frame");
        }
    }

    fn set_tray(&mut self, state: TrayState) {
        if self.tray.as_ref() != Some(&state) {
            self.item.setMenu(Some(&self.controller.menu(&state)));
            self.tray = Some(state);
        }
    }

    fn set_timer(&mut self, kind: TimerKind, interval: Option<Duration>) {
        if let Some(old) = self.timers.remove(&kind) {
            old.invalidate();
        }
        if let Some(interval) = interval {
            let tick = RcBlock::new(move |_| dispatch(PlatformEvent::Timer(kind)));
            // SAFETY: scheduled on the main thread, the block captures only the timer kind.
            let timer = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_repeats_block(
                    interval.as_secs_f64(),
                    kind != TimerKind::HostCopied,
                    &tick,
                )
            };
            self.timers.insert(kind, timer);
        }
    }

    fn request_paste(&mut self) {
        // SAFETY: AppKit's plain string pasteboard type.
        let plain = unsafe { NSPasteboardTypeString };
        if let Some(text) = NSPasteboard::generalPasteboard().stringForType(plain) {
            input(InputEvent::Paste(text.to_string()));
        }
    }

    fn quit(&mut self) {
        self.quitting = true;
        self.app.stop(None);
        // stop: takes effect after the next event, even when quitting from a menu.
        let wake = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined, NSPoint::ZERO, NSEventModifierFlags::empty(),
            0., 0, None, 0, 0, 0);
        if let Some(wake) = wake {
            self.app.postEvent_atStart(&wake, true);
        } else {
            tracing::error!("could not wake the DeskStream run loop for shutdown");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn synchronous_callbacks_wait_for_the_handler_and_preserve_order() {
        use PlatformEvent::*;
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        HANDLER.replace(Some(Box::new(move |event| {
            let mut log = log.borrow_mut();
            match event {
                SystemThemeChanged(true) => {
                    enqueue([WindowFocused(true), Redraw]);
                    log.push("theme");
                }
                Wake => {
                    input(InputEvent::Paste("test".into()));
                    log.push("wake");
                }
                WindowFocused(true) => log.push("focus"),
                Redraw => log.push("redraw"),
                Input(InputEvent::Paste(text)) if text == "test" => log.push("paste"),
                other => panic!("unexpected event {other:?}"),
            }
        })));
        enqueue([SystemThemeChanged(true), Wake]);
        HANDLER.take();
        assert_eq!(
            *seen.borrow(),
            ["theme", "wake", "focus", "redraw", "paste"]
        );
    }
}
