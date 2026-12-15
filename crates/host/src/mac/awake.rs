//! Wakes the Mac's display as a session starts and keeps it awake while the session shows it.
//! A display that is off has nothing for ScreenCaptureKit to capture, and with nobody at the Mac
//! and no input from the PC, macOS would turn it off on its idle timer and then sleep.

use objc2_core_foundation::CFString;
use objc2_io_kit::{
    IOPMAssertionCreateWithName, IOPMAssertionDeclareUserActivity, IOPMAssertionID,
    IOPMAssertionRelease, IOPMUserActiveType, IOReturn, kIOPMAssertionLevelOn, kIOReturnSuccess,
};
use tracing::warn;

/// Holds the display awake until dropped.
pub struct KeepAwake {
    /// The activity that woke the display, and the hold that keeps it on.
    ids: Vec<IOPMAssertionID>,
}

impl KeepAwake {
    /// Whatever macOS refuses is logged and left out; the display may then sleep as before.
    pub fn new() -> Self {
        let name = CFString::from_static_str("macstream session");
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
        Self { ids }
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
            held.contains("PreventUserIdleDisplaySleep named: \"macstream session\""),
            "{held}"
        );
        drop(awake);
        let after = listed();
        assert!(!after.contains("PreventUserIdleDisplaySleep"), "{after}");
    }
}
