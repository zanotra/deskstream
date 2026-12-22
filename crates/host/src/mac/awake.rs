//! Keeps the Mac's display on and prevents macOS from throttling the host while a session runs.
//! A display that is off has nothing for ScreenCaptureKit to capture, and an LSUIElement menu-bar
//! app with no visible window can be moved to background QoS and timer coalescing unless it holds
//! a latency-critical activity.

use dispatch2::DispatchQoS;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFString;
use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, ns_string};
use objc2_io_kit::{
    IOPMAssertionCreateWithName, IOPMAssertionDeclareUserActivity, IOPMAssertionID,
    IOPMAssertionRelease, IOPMUserActiveType, IOReturn, kIOPMAssertionLevelOn, kIOReturnSuccess,
};
use tracing::warn;

/// Holds the display awake and a latency-critical activity token until dropped.
pub struct KeepAwake {
    /// The activity that woke the display, and the hold that keeps it on.
    ids: Vec<IOPMAssertionID>,
    /// Disables App Nap and timer coalescing while a session is active.
    _activity: LatencyActivity,
}

struct LatencyActivity(Retained<ProtocolObject<dyn NSObjectProtocol>>);

// SAFETY: NSProcessInfo's beginActivityWithOptions:reason: and endActivity: are thread-safe, and
// the opaque token is only handed back to endActivity: on Drop.
unsafe impl Send for LatencyActivity {}
unsafe impl Sync for LatencyActivity {}

impl LatencyActivity {
    fn new() -> Self {
        let token = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
            NSActivityOptions::UserInteractive,
            ns_string!("DeskStream session"),
        );
        Self(token)
    }
}

impl Drop for LatencyActivity {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the token returned by `beginActivityWithOptions_reason`.
        unsafe {
            NSProcessInfo::processInfo().endActivity(&self.0);
        }
    }
}

/// Requests user-interactive QoS for the calling thread so macOS schedules packet and frame work
/// on performance cores instead of throttling an LSUIElement host to efficiency cores.
pub fn raise_thread_qos() {
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(
            qos_class: u32,
            relative_priority: libc::c_int,
        ) -> libc::c_int;
    }
    // SAFETY: QOS_CLASS_USER_INTERACTIVE with relative priority 0 is valid on macOS.
    let status = unsafe { pthread_set_qos_class_self_np(DispatchQoS::UserInteractive.0, 0) };
    if status != 0 {
        warn!(status, "could not raise thread QoS class");
    }
}

impl KeepAwake {
    /// Whatever macOS refuses is logged and left out; the display may then sleep as before.
    pub fn new() -> Self {
        let name = CFString::from_static_str("DeskStream session");
        let mut ids = Vec::with_capacity(2);
        let mut woke: IOPMAssertionID = 0;
        // As if someone at the Mac touched it, which turns the display on.
        // SAFETY: a valid name and out pointer; the assertion is released on drop.
        let result = unsafe {
            IOPMAssertionDeclareUserActivity(Some(&name), IOPMUserActiveType::Local, &mut woke)
        };
        keep(
            result,
            woke,
            &mut ids,
            "could not wake the display for the session",
        );
        let mut held: IOPMAssertionID = 0;
        // SAFETY: as above.
        let result = unsafe {
            IOPMAssertionCreateWithName(
                Some(&CFString::from_static_str("PreventUserIdleDisplaySleep")),
                kIOPMAssertionLevelOn,
                Some(&name),
                &mut held,
            )
        };
        keep(
            result,
            held,
            &mut ids,
            "could not keep the display awake for the session",
        );
        Self {
            ids,
            _activity: LatencyActivity::new(),
        }
    }
}

fn keep(result: IOReturn, id: IOPMAssertionID, ids: &mut Vec<IOPMAssertionID>, failed: &str) {
    if result == kIOReturnSuccess {
        ids.push(id);
    } else {
        warn!(result, "{failed}");
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        for &id in &self.ids {
            let result = IOPMAssertionRelease(id);
            if result != kIOReturnSuccess {
                warn!(result, "could not let the display sleep again");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The assertions macOS lists for this process, as `pmset` shows them.
    fn listed() -> String {
        let output = std::process::Command::new("pmset")
            .args(["-g", "assertions"])
            .output()
            .unwrap_or_else(|error| panic!("pmset runs on every Mac: {error}"));
        let pid = format!("pid {}(", std::process::id());
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.contains(&pid))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_session_holds_the_display_awake_until_it_ends() {
        let awake = KeepAwake::new();
        assert_eq!(awake.ids.len(), 2, "both the wake and the hold");
        let held = listed();
        println!("{held}");
        assert!(
            held.contains("PreventUserIdleDisplaySleep named: \"DeskStream session\""),
            "{held}"
        );
        drop(awake);
        let after = listed();
        assert!(!after.contains("PreventUserIdleDisplaySleep"), "{after}");
    }
}
