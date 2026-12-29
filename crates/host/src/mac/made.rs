//! Displays the host makes for sessions, through CoreGraphics' private CGVirtualDisplay classes
//! (the ones BetterDisplay uses).
//!
//! Each display lives in a child process, `deskstream host make-display`: macOS shows a new
//! display wherever it likes, moving the user's own ones aside, and once a process moves it back
//! out of the way the display stays until that process exits. So the child makes the display,
//! places it right of every other one, reports its id and waits; the display goes when the child
//! exits, which it does when the host closes its stdin or dies.
//!
//! The classes are looked up when the host starts; a macOS without them, or with a changed
//! shape, leaves the host showing its own displays only.

use std::convert::Infallible;
use std::ffi::CStr;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use deskstream_proto::control::VirtualMode;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{msg_send, sel};
use objc2_core_foundation::CGSize;
use objc2_core_graphics::{
    CGBeginDisplayConfiguration, CGCancelDisplayConfiguration, CGCompleteDisplayConfiguration,
    CGConfigureDisplayOrigin, CGConfigureOption, CGDirectDisplayID, CGDisplayBounds,
    CGDisplayConfigRef, CGDisplayModelNumber, CGDisplaySerialNumber, CGDisplayVendorNumber,
    CGError,
};
use objc2_foundation::{NSArray, NSString};
use tracing::{info, warn};

use super::display::{self, Display};

/// How long macOS may take to bring a new display online.
const ONLINE_WITHIN: Duration = Duration::from_secs(3);

/// How long macOS may refuse a display with the serial of one that has just gone: it lets a
/// display go some time after the process that held it has exited.
const LET_GO_WITHIN: Duration = Duration::from_secs(3);

/// How long the host waits for the child to start and report its display.
const REPORTED_WITHIN: Duration = Duration::from_secs(8);

/// How long a child told to go may take before it is killed.
const EXITS_WITHIN: Duration = Duration::from_secs(1);

/// "MS" and "VD": any pair works. Together with the serial they name the display to macOS.
const VENDOR: u32 = 0x4d53;
const PRODUCT: u32 = 0x5644;

/// Points per inch the display claims, a desktop monitor's, so macOS sizes text sensibly.
const POINTS_PER_INCH: f64 = 110.0;

const DESCRIPTOR: &CStr = c"CGVirtualDisplayDescriptor";
const DISPLAY: &CStr = c"CGVirtualDisplay";
const MODE: &CStr = c"CGVirtualDisplayMode";
const SETTINGS: &CStr = c"CGVirtualDisplaySettings";

/// Every class and instance method this module calls, so a macOS that changed them is caught
/// before any call.
fn methods() -> [(&'static CStr, Sel); 14] {
    [
        (DESCRIPTOR, sel!(setQueue:)),
        (DESCRIPTOR, sel!(setName:)),
        (DESCRIPTOR, sel!(setMaxPixelsWide:)),
        (DESCRIPTOR, sel!(setMaxPixelsHigh:)),
        (DESCRIPTOR, sel!(setSizeInMillimeters:)),
        (DESCRIPTOR, sel!(setVendorID:)),
        (DESCRIPTOR, sel!(setProductID:)),
        (DESCRIPTOR, sel!(setSerialNum:)),
        (DISPLAY, sel!(initWithDescriptor:)),
        (DISPLAY, sel!(applySettings:)),
        (DISPLAY, sel!(displayID)),
        (MODE, sel!(initWithWidth:height:refreshRate:)),
        (SETTINGS, sel!(setModes:)),
        (SETTINGS, sel!(setHiDPI:)),
    ]
}

/// Whether this macOS has the classes, in the shape this module expects.
pub fn available() -> bool {
    methods().iter().all(|(class, method)| {
        AnyClass::get(class).is_some_and(|class| class.instance_method(*method).is_some())
    })
}

fn class(name: &CStr) -> Result<&'static AnyClass, String> {
    AnyClass::get(name).ok_or_else(|| "this macOS cannot make displays".to_owned())
}

/// Whether the host made display `id`.
pub fn is_made(id: CGDirectDisplayID) -> bool {
    CGDisplayVendorNumber(id) == VENDOR && CGDisplayModelNumber(id) == PRODUCT
}

/// Whether display `id` is the one the host made with `serial`.
pub fn is_made_with(id: CGDirectDisplayID, serial: u32) -> bool {
    is_made(id) && CGDisplaySerialNumber(id) == serial
}

/// A display the host made, in its own child process. Dropping it removes the display.
pub struct MadeDisplay {
    pub id: CGDirectDisplayID,
    pub mode: VirtualMode,
    /// With the vendor and product, what macOS knows the display by and keeps its settings
    /// under.
    pub serial: u32,
    pub name: String,
    _holder: Holder,
    /// Set once the child has gone.
    gone: Arc<AtomicBool>,
}

/// The child process holding a display. Dropping it tells the child to go, and kills it if it
/// does not.
struct Holder {
    child: Child,
    /// Closing it tells the child to go.
    stdin: Option<ChildStdin>,
    /// Set before the host lets the display go, so the watcher knows an exit was asked for.
    released: Arc<AtomicBool>,
}

impl MadeDisplay {
    /// Makes a display of `mode` called `name` and waits until macOS shows it. When the child
    /// goes without being asked, `lost` is called with the display's id.
    pub fn new(
        mode: VirtualMode,
        serial: u32,
        name: String,
        lost: impl FnOnce(CGDirectDisplayID) + Send + 'static,
    ) -> Result<Self, String> {
        let program = std::env::current_exe()
            .map_err(|error| format!("cannot find the host's own program: {error}"))?;
        let mut child = Command::new(program)
            .args(["host", "make-display"])
            .arg(mode.to_string())
            .arg("--serial")
            .arg(serial.to_string())
            .arg("--name")
            .arg(&name)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("cannot start the process that makes displays: {error}"))?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(stdout), Some(mut stderr)) = (stdout, stderr) else {
            unreachable!("both were asked for as pipes");
        };
        let released = Arc::new(AtomicBool::new(false));
        let gone = Arc::new(AtomicBool::new(false));
        let (reported, report) = mpsc::channel();
        std::thread::Builder::new()
            .name("deskstream-made-display".to_owned())
            .spawn({
                let (released, gone) = (Arc::clone(&released), Arc::clone(&gone));
                move || watch(stdout, &reported, &released, &gone, lost)
            })
            .map_err(|error| format!("cannot watch the process that makes displays: {error}"))?;
        let holder = Holder {
            child,
            stdin,
            released,
        };
        match report.recv_timeout(REPORTED_WITHIN) {
            Ok(id) => {
                info!(display = id, %mode, name, "made a display");
                Ok(Self {
                    id,
                    mode,
                    serial,
                    name,
                    _holder: holder,
                    gone,
                })
            }
            Err(_) => {
                drop(holder);
                let mut said = String::new();
                // The child has exited or been killed by now, so this ends.
                let _ = stderr.read_to_string(&mut said);
                Err(said
                    .lines()
                    .last()
                    .and_then(|line| line.strip_prefix("deskstream: "))
                    .map_or_else(
                        || "the process that makes displays did not answer".to_owned(),
                        str::to_owned,
                    ))
            }
        }
    }

    /// The display as a session shows it, sized by the mode asked for: macOS may not report the
    /// mode yet when the display has just appeared.
    pub fn display(&self) -> Display {
        Display {
            id: self.id,
            pixels: self.mode.pixels(),
            refresh_hz: f64::from(self.mode.refresh_hz),
        }
    }

    /// Whether the display is gone, the child having exited.
    pub fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Acquire)
    }
}

/// Reads the display's id from the child, hands it to `reported`, then waits for the child's
/// output to end, which it does when the child exits.
fn watch(
    stdout: impl Read,
    reported: &mpsc::Sender<CGDirectDisplayID>,
    released: &AtomicBool,
    gone: &AtomicBool,
    lost: impl FnOnce(CGDirectDisplayID),
) {
    let mut lines = BufReader::new(stdout).lines();
    let Some(Ok(line)) = lines.next() else {
        return;
    };
    let Ok(id) = line.trim().parse::<CGDirectDisplayID>() else {
        warn!(
            line,
            "the process that makes displays said something unexpected"
        );
        return;
    };
    if reported.send(id).is_err() {
        return;
    }
    lines.for_each(drop);
    gone.store(true, Ordering::Release);
    if !released.load(Ordering::Acquire) {
        warn!(display = id, "the process holding a made display exited");
        lost(id);
    }
}

impl Drop for MadeDisplay {
    fn drop(&mut self) {
        if !self.is_gone() {
            info!(display = self.id, mode = %self.mode, "removing a made display");
        }
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        self.released.store(true, Ordering::Release);
        self.stdin = None;
        let started = Instant::now();
        while started.elapsed() < EXITS_WITHIN {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        warn!(
            pid = self.child.id(),
            "the process holding a made display did not exit; killing it"
        );
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The child's side, `deskstream host make-display`: makes a display of `mode`, places it right
/// of every other display, writes its id on stdout and keeps it until stdin closes.
pub fn serve(mode: VirtualMode, serial: u32, name: &str) -> Result<Infallible, String> {
    if !available() {
        return Err("this macOS cannot make displays".to_owned());
    }
    mode.check()?;
    let queue = DispatchQueue::new("deskstream-display", DispatchQueueAttr::SERIAL);
    let (pixels_wide, pixels_high) = mode.pixels();
    let size = CGSize {
        width: f64::from(mode.width) * 25.4 / POINTS_PER_INCH,
        height: f64::from(mode.height) * 25.4 / POINTS_PER_INCH,
    };
    let name = NSString::from_str(name);
    // SAFETY: every method was checked to exist by `available`, and each takes the types
    // passed here, as BetterDisplay and Chromium's tests call them.
    let made: Retained<AnyObject> = unsafe {
        let descriptor: Retained<AnyObject> = msg_send![class(DESCRIPTOR)?, new];
        let queue_object: *const AnyObject = (&*queue as *const DispatchQueue).cast();
        let _: () = msg_send![&descriptor, setQueue: queue_object];
        let _: () = msg_send![&descriptor, setName: &*name];
        let _: () = msg_send![&descriptor, setMaxPixelsWide: pixels_wide];
        let _: () = msg_send![&descriptor, setMaxPixelsHigh: pixels_high];
        let _: () = msg_send![&descriptor, setSizeInMillimeters: size];
        let _: () = msg_send![&descriptor, setVendorID: VENDOR];
        let _: () = msg_send![&descriptor, setProductID: PRODUCT];
        let _: () = msg_send![&descriptor, setSerialNum: serial];
        let started = Instant::now();
        loop {
            let allocated: Allocated<AnyObject> = msg_send![class(DISPLAY)?, alloc];
            let made: Option<Retained<AnyObject>> =
                msg_send![allocated, initWithDescriptor: &*descriptor];
            if let Some(made) = made {
                break made;
            }
            if started.elapsed() > LET_GO_WITHIN {
                return Err("macOS would not make the display".to_owned());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    // SAFETY: as above. The mode's width and height are in points; HiDPI doubles the pixels.
    let applied = unsafe {
        let allocated: Allocated<AnyObject> = msg_send![class(MODE)?, alloc];
        let shape: Retained<AnyObject> = msg_send![
            allocated,
            initWithWidth: mode.width,
            height: mode.height,
            refreshRate: f64::from(mode.refresh_hz)
        ];
        let modes = NSArray::from_retained_slice(&[shape]);
        let settings: Retained<AnyObject> = msg_send![class(SETTINGS)?, new];
        let _: () = msg_send![&settings, setModes: &*modes];
        let _: () = msg_send![&settings, setHiDPI: u32::from(mode.hidpi)];
        let applied: Bool = msg_send![&made, applySettings: &*settings];
        applied.as_bool()
    };
    if !applied {
        return Err(format!("macOS would not show a display at {mode}"));
    }
    // SAFETY: as above.
    let id: CGDirectDisplayID = unsafe { msg_send![&made, displayID] };
    let started = Instant::now();
    while !display::is_online(id) {
        if started.elapsed() > ONLINE_WITHIN {
            return Err(format!("macOS made display {id} but never showed it"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    place(id)?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{id}")
        .and_then(|()| stdout.flush())
        .map_err(|error| format!("cannot tell the host about display {id}: {error}"))?;
    std::thread::spawn(|| {
        // Ends when the host closes stdin or exits.
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        std::process::exit(0);
    });
    // `made` and `queue` live until the process exits, which removes the display.
    let _keep = (made, queue);
    dispatch2::dispatch_main()
}

/// Moves `id` right of every other display, top edges level with the main display's. The
/// change lasts until this process exits.
fn place(id: CGDirectDisplayID) -> Result<(), String> {
    let right = display::shown()
        .into_iter()
        .filter(|&other| other != id)
        .map(|other| {
            let bounds = CGDisplayBounds(other);
            (bounds.origin.x + bounds.size.width) as i32
        })
        .max()
        .unwrap_or(0);
    let mut config: CGDisplayConfigRef = std::ptr::null_mut();
    // SAFETY: `config` is a valid out pointer, used only between begin and complete.
    let error = unsafe {
        let begun = CGBeginDisplayConfiguration(&mut config);
        if begun != CGError::Success {
            begun
        } else {
            let origin = CGConfigureDisplayOrigin(config, id, right, 0);
            if origin != CGError::Success {
                CGCancelDisplayConfiguration(config);
                origin
            } else {
                CGCompleteDisplayConfiguration(config, CGConfigureOption::ForAppOnly)
            }
        }
    };
    if error != CGError::Success {
        return Err(format!("cannot place display {id}: {error:?}"));
    }
    Ok(())
}
