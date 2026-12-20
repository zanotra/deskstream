//! The menu bar item. The menu is rebuilt each time it opens, from the host's live status, so no
//! other thread ever touches AppKit.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};

use deskstream_net::host::Host;
use deskstream_net::identity::Fingerprint;
use deskstream_proto::control::VirtualMode;
use deskstream_proto::share::Sharing;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSAlert, NSApplication, NSApplicationActivationPolicy, NSControlStateValueOff,
    NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSEventType, NSImage, NSMenu,
    NSMenuDelegate, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_core_graphics::CGDirectDisplayID;
use objc2_foundation::{NSData, NSObject, NSObjectProtocol, NSPoint, NSSize, NSString, ns_string};

use super::made_displays::MadeDisplays;
use super::permissions;
use crate::control::KeepMadeDisplays;

// The foreground host runs once per process. A signal can arrive before app.run()
// or while AppKit is running a nested event loop.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static STATUS_MENU: Cell<Option<Retained<NSMenu>>> = const { Cell::new(None) };
}

pub struct MenuIvars {
    host: Host,
    made: MadeDisplays,
    /// The paired clients in the menu's order, so an item's tag names one.
    clients: RefCell<Vec<(Fingerprint, bool)>>,
    /// The made displays in the menu's order, likewise.
    displays: RefCell<Vec<CGDirectDisplayID>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class adds no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DeskstreamMenuController"]
    #[ivars = MenuIvars]
    struct MenuController;

    unsafe impl NSObjectProtocol for MenuController {}

    unsafe impl NSMenuDelegate for MenuController {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            self.rebuild(menu);
        }

        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _menu: &NSMenu) {
            if STOP_REQUESTED.load(Ordering::Acquire) {
                request_stop();
            }
        }
    }

    impl MenuController {
        #[unsafe(method(pairDevice:))]
        fn pair_device(&self, _sender: Option<&AnyObject>) {
            let pin = self.ivars().host.open_pairing();
            let minutes = deskstream_net::PAIRING_WINDOW.as_secs() / 60;
            alert(
                self.mtm(),
                &format!("Pairing PIN: {pin}"),
                &format!("Enter this PIN on the PC within {minutes} minutes."),
            );
        }

        #[unsafe(method(toggleClipboard:))]
        fn toggle_clipboard(&self, sender: Option<&NSMenuItem>) {
            let Some(index) = sender.and_then(|item| usize::try_from(item.tag()).ok()) else {
                return;
            };
            let Some((fingerprint, shared)) = self.ivars().clients.borrow().get(index).copied()
            else {
                return;
            };
            let sharing = Sharing { clipboard: !shared };
            if let Err(error) = self.ivars().host.set_sharing(fingerprint, sharing) {
                alert(
                    self.mtm(),
                    "Could Not Change Clipboard Sharing",
                    &format!("{error}"),
                );
            }
        }

        #[unsafe(method(cancelFiles:))]
        fn cancel_files(&self, _sender: Option<&AnyObject>) {
            self.ivars().host.cancel_files();
        }

        #[unsafe(method(toggleKeepDisplays:))]
        fn toggle_keep_displays(&self, _sender: Option<&AnyObject>) {
            let made = &self.ivars().made;
            if let Err(error) = made.set_keep(&self.ivars().host, !made.keeps()) {
                alert(self.mtm(), "Could Not Change Keeping Displays", &error);
            }
        }

        #[unsafe(method(removeMadeDisplay:))]
        fn remove_made_display(&self, sender: Option<&NSMenuItem>) {
            let Some(index) = sender.and_then(|item| usize::try_from(item.tag()).ok()) else {
                return;
            };
            if let Some(&id) = self.ivars().displays.borrow().get(index) {
                self.ivars().made.remove(&[id]);
            }
        }

        #[unsafe(method(removeAllMadeDisplays:))]
        fn remove_all_made_displays(&self, _sender: Option<&AnyObject>) {
            self.ivars().made.remove(&self.ivars().displays.borrow());
        }

        #[unsafe(method(openScreenRecording:))]
        fn open_screen_recording(&self, _sender: Option<&AnyObject>) {
            crate::engine::open_screen_recording_settings();
        }

        #[unsafe(method(openAccessibility:))]
        fn open_accessibility(&self, _sender: Option<&AnyObject>) {
            crate::engine::open_accessibility_settings();
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            request_stop();
        }
    }
);

impl MenuController {
    fn new(mtm: MainThreadMarker, host: Host, made: MadeDisplays) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(MenuIvars {
            host,
            made,
            clients: RefCell::default(),
            displays: RefCell::default(),
        });
        // SAFETY: plain NSObject initialisation.
        unsafe { msg_send![super(this), init] }
    }

    fn item(&self, title: &str, action: Option<Sel>) -> Retained<NSMenuItem> {
        let mtm = self.mtm();
        // SAFETY: the actions are methods of this controller, which is the target.
        unsafe {
            let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                action,
                ns_string!(""),
            );
            if action.is_some() {
                item.setTarget(Some(self));
            } else {
                item.setEnabled(false);
            }
            item
        }
    }

    fn rebuild(&self, menu: &NSMenu) {
        let mtm = self.mtm();
        menu.removeAllItems();
        let status = self.ivars().host.status().borrow().clone();
        let line = match (&status.session, &status.pairing_pin) {
            (Some(client), _) => format!("Connected to {}", client.name),
            (None, Some(pin)) => format!("Pairing PIN: {pin}"),
            (None, None) => "Waiting for a Connection".to_owned(),
        };
        menu.addItem(&self.item(&line, None));
        // As it stood when the menu opened: the menu is rebuilt only then.
        if let Some(receiving) = self.ivars().host.share_status().and_then(|s| s.receiving) {
            let files = match receiving.files {
                0 => "Files".to_owned(),
                1 => "1 File".to_owned(),
                files => format!("{files} Files"),
            };
            let line = format!("Receiving {files}: {}%", receiving.percent());
            menu.addItem(&self.item(&line, None));
            menu.addItem(&self.item("Cancel Receiving Files", Some(sel!(cancelFiles:))));
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        if !permissions::screen_recording_allowed() {
            menu.addItem(&self.item("Allow Screen Recording…", Some(sel!(openScreenRecording:))));
        }
        if !permissions::accessibility_allowed(false) {
            menu.addItem(&self.item("Allow Accessibility…", Some(sel!(openAccessibility:))));
        }
        menu.addItem(&self.item("Pair a Device…", Some(sel!(pairDevice:))));
        if self.ivars().made.available() {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            self.add_made_displays(menu);
        }
        let paired = self.ivars().host.paired_clients();
        if !paired.is_empty() {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
        }
        for (index, client) in paired.iter().enumerate() {
            let title = format!("Share Clipboard with {}", client.name);
            let item = self.item(&title, Some(sel!(toggleClipboard:)));
            item.setTag(index as isize);
            item.setState(if client.share_clipboard {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
            menu.addItem(&item);
        }
        *self.ivars().clients.borrow_mut() = paired
            .iter()
            .map(|client| (client.fingerprint, client.share_clipboard))
            .collect();
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&self.item("Quit deskstream Host", Some(sel!(quit:))));
    }

    /// The keep setting, and a submenu removing each made display there is.
    fn add_made_displays(&self, menu: &NSMenu) {
        let mtm = self.mtm();
        let made = &self.ivars().made;
        let keep = self.item(
            "Keep Displays Made for Sessions",
            Some(sel!(toggleKeepDisplays:)),
        );
        keep.setState(if made.keeps() {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&keep);
        let listed = made.list();
        *self.ivars().displays.borrow_mut() = listed.iter().map(|listed| listed.id).collect();
        if listed.is_empty() {
            return;
        }
        let submenu = NSMenu::new(mtm);
        submenu.setAutoenablesItems(false);
        for (index, listed) in listed.iter().enumerate() {
            let title = format!("Remove {}, {}", listed.name, describe(listed.mode));
            let item = self.item(&title, Some(sel!(removeMadeDisplay:)));
            item.setTag(index as isize);
            submenu.addItem(&item);
        }
        submenu.addItem(&NSMenuItem::separatorItem(mtm));
        submenu.addItem(&self.item("Remove All", Some(sel!(removeAllMadeDisplays:))));
        let holder = self.item("Displays Made for Sessions", None);
        holder.setEnabled(true);
        holder.setSubmenu(Some(&submenu));
        menu.addItem(&holder);
    }
}

/// A made display's shape as people read it, such as "2560x1440 at 240 Hz, HiDPI".
fn describe(mode: VirtualMode) -> String {
    let hidpi = if mode.hidpi { ", HiDPI" } else { "" };
    format!(
        "{}x{} at {} Hz{hidpi}",
        mode.width, mode.height, mode.refresh_hz
    )
}

fn alert(mtm: MainThreadMarker, message: &str, detail: &str) {
    let app = NSApplication::sharedApplication(mtm);
    // An accessory app is never frontmost on its own; without this the alert opens behind.
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(message));
    alert.setInformativeText(&NSString::from_str(detail));
    alert.addButtonWithTitle(ns_string!("Done"));
    if !STOP_REQUESTED.load(Ordering::Acquire) {
        alert.runModal();
    }
    if STOP_REQUESTED.load(Ordering::Acquire) {
        // The first stop may have ended only the alert's modal loop.
        request_stop();
    }
}

/// Return from AppKit's run loop so the host drops before the process exits.
pub(crate) fn request_stop() {
    STOP_REQUESTED.store(true, Ordering::Release);
    dispatch2::DispatchQueue::main().exec_async(|| {
        let mtm = MainThreadMarker::new().expect("the main queue runs on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        if let Some(menu) = STATUS_MENU.take() {
            menu.cancelTracking();
        }
        if app.modalWindow().is_some() {
            app.abortModal();
        }
        app.stop(None);
        // AppKit checks for stop only after processing an event.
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
    });
}

/// Runs the menu bar app on the main thread until the user quits.
pub(crate) fn run(mtm: MainThreadMarker, host: Host, made: MadeDisplays) {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    if !permissions::screen_recording_allowed() {
        permissions::request_screen_recording();
    }
    permissions::accessibility_allowed(true);

    let controller = MenuController::new(mtm, host, made);
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    menu.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    controller.rebuild(&menu);

    let item: Retained<NSStatusItem> =
        NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        let data = NSData::with_bytes(include_bytes!(concat!(env!("OUT_DIR"), "/menu.png")));
        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
            image.setSize(NSSize::new(18.0, 18.0));
            image.setTemplate(true);
            image.setAccessibilityDescription(Some(ns_string!("deskstream Host")));
            button.setImage(Some(&image));
        } else {
            tracing::warn!("could not decode the embedded menu.png, using the app name");
            button.setTitle(ns_string!("deskstream"));
        }
    }
    item.setMenu(Some(&menu));

    if !STOP_REQUESTED.load(Ordering::Acquire) {
        STATUS_MENU.set(Some(menu));
        app.run();
        STATUS_MENU.take();
    }
    // Keep the menu's target and the status item alive for the app's lifetime.
    drop((controller, item));
}
