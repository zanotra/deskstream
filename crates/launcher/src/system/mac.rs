//! What the launcher asks of macOS: one copy running, starting at sign-in via a LaunchAgent,
//! reduced motion, double-click interval, opening a file, and a last word when it cannot start.

use std::io::{ErrorKind, IsTerminal};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAlert, NSAlertStyle, NSApplication, NSEvent, NSPasteboard, NSPasteboardTypeString,
    NSWorkspace,
};
use objc2_foundation::{NSString, ns_string};

use super::launch_agent_plist;

const LAUNCH_AGENT: &str = "com.zanotra.deskstream.plist";

/// The running launcher's Unix socket. Holding it marks this copy as the one running.
pub struct Instance {
    listener: UnixListener,
}

impl Instance {
    /// Claims the launcher for this process, or None after asking the copy already running to
    /// show its window.
    pub fn claim(data_dir: &Path) -> Result<Option<Self>> {
        let path = data_dir.join("launcher.sock");
        if path.exists() {
            if UnixStream::connect(&path).is_ok() {
                return Ok(None);
            }
            std::fs::remove_file(&path)
                .with_context(|| format!("could not remove stale socket {}", path.display()))?;
        }
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("could not create {}", data_dir.display()))?;
        let listener = UnixListener::bind(&path)
            .with_context(|| format!("could not bind {}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("could not set permissions on {}", path.display()))?;
        Ok(Some(Self { listener }))
    }

    /// Calls `show` each time another copy starts, for as long as the process runs.
    pub fn listen(self, show: impl Fn() + Send + 'static) -> Result<()> {
        std::thread::Builder::new()
            .name("deskstream-instance".into())
            .spawn(move || {
                for incoming in self.listener.incoming() {
                    if incoming.is_ok() {
                        show();
                    }
                }
            })
            .context("could not start the launcher's instance thread")?;
        Ok(())
    }
}

/// Whether macOS's Reduce Motion accessibility setting is off.
pub fn animates() -> bool {
    !NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

pub fn double_click_time() -> i64 {
    let ms = (NSEvent::doubleClickInterval() * 1000.0).round() as i64;
    ms.clamp(200, 2000)
}

fn plist_path() -> Result<PathBuf> {
    let base = directories::BaseDirs::new().context("could not find the home directory")?;
    Ok(base
        .home_dir()
        .join("Library/LaunchAgents")
        .join(LAUNCH_AGENT))
}

/// Whether a LaunchAgent starts deskstream at sign-in.
pub fn starts_at_sign_in() -> bool {
    plist_path().is_ok_and(|path| path.exists())
}

/// Nothing to carry over on macOS: the pre-rename app had no LaunchAgent.
pub fn carry_over_sign_in(_data_dir: Option<&Path>) -> Result<()> {
    Ok(())
}

/// Adds or removes the user's LaunchAgent plist for starting in the background at sign-in.
pub fn start_at_sign_in(enabled: bool, data_dir: Option<&Path>) -> Result<()> {
    let path = plist_path()?;
    if !enabled {
        match std::fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| format!("could not remove {}", path.display()));
            }
        }
    }
    let exe = std::env::current_exe().context("could not find the deskstream executable")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let content = launch_agent_plist(&exe, data_dir);
    let temp = path.with_extension("plist.tmp");
    std::fs::write(&temp, content)
        .with_context(|| format!("could not write {}", temp.display()))?;
    std::fs::rename(&temp, &path)
        .with_context(|| format!("could not install {}", path.display()))?;
    Ok(())
}

/// Opens `path` in the default Mac app for its kind of file.
pub fn open_file(path: &Path) -> Result<()> {
    std::process::Command::new("/usr/bin/open")
        .arg(path)
        .spawn()
        .with_context(|| format!("could not open {}", path.display()))?;
    Ok(())
}

/// Opens a web page in the default browser.
pub fn open_url(url: &str) -> Result<()> {
    std::process::Command::new("/usr/bin/open")
        .arg(url)
        .spawn()
        .with_context(|| format!("could not open {url}"))?;
    Ok(())
}

/// Copies plain text to the Mac's general pasteboard.
pub fn copy_text(text: &str) -> Result<()> {
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    // SAFETY: `NSPasteboardTypeString` is a constant AppKit pasteboard type string.
    let ok =
        pasteboard.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
    if !ok {
        anyhow::bail!("could not copy to the clipboard");
    }
    Ok(())
}

/// Prints `text` when started from a terminal, or shows an alert dialog when launched from Finder.
pub fn tell(text: &str, error: bool) {
    if std::io::stderr().is_terminal() {
        eprintln!("{text}");
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("{text}");
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(if error {
        NSAlertStyle::Critical
    } else {
        NSAlertStyle::Informational
    });
    alert.setMessageText(ns_string!("deskstream"));
    alert.setInformativeText(&NSString::from_str(text));
    alert.addButtonWithTitle(ns_string!("OK"));
    alert.runModal();
}
