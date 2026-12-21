//! Replacing the running `deskstream.exe`. Windows lets a running program's file be renamed but
//! not overwritten, so the old copy moves aside to `<name>.old` and the new one takes its name.
//! The next start deletes the old copy once nothing runs it.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

use crate::{Release, download};

/// A verified download beside the running copy, removed unless it is swapped in.
pub struct Staged {
    exe: PathBuf,
    new: PathBuf,
}

/// The new copy in the running copy's place, with the old one beside it.
pub struct Swapped {
    exe: PathBuf,
    old: PathBuf,
}

fn beside(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn current() -> Result<PathBuf> {
    std::env::current_exe().context("could not find deskstream's executable")
}

/// Downloads the release beside the running copy and checks it against the signed checksum.
pub fn stage(release: &Release, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<Staged> {
    let exe = current()?;
    let new = beside(&exe, ".new");
    // Creating the file first finds out whether this folder takes a new copy at all.
    File::create(&new).with_context(|| {
        let folder = exe.parent().unwrap_or(&exe);
        format!(
            "cannot write to {}. Download the new version from the release page",
            folder.display()
        )
    })?;
    let staged = Staged { exe, new };
    download(release, &staged.new, progress)?;
    Ok(staged)
}

impl Staged {
    /// Moves the running copy aside and puts the new one in its place.
    pub fn swap(self) -> Result<Swapped> {
        let old = beside(&self.exe, ".old");
        remove(&old).with_context(|| format!("could not remove {}", old.display()))?;
        rename(&self.exe, &old)?;
        if let Err(error) = rename(&self.new, &self.exe) {
            if let Err(back) = rename(&old, &self.exe) {
                tracing::error!("{back:#}");
            }
            return Err(error);
        }
        Ok(Swapped {
            exe: self.exe.clone(),
            old,
        })
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Err(error) = remove(&self.new) {
            tracing::warn!("could not remove {}: {error}", self.new.display());
        }
    }
}

impl Swapped {
    /// Where the new copy now is.
    pub fn exe(&self) -> &Path {
        &self.exe
    }

    /// Puts the old copy back.
    pub fn undo(self) -> Result<()> {
        let new = beside(&self.exe, ".new");
        rename(&self.exe, &new)?;
        rename(&self.old, &self.exe)?;
        remove(&new).with_context(|| format!("could not remove {}", new.display()))
    }

    /// Starts the new copy with `args`, for this one to quit.
    pub fn relaunch(&self, args: &[OsString]) -> Result<()> {
        Command::new(&self.exe)
            .args(args)
            .spawn()
            .with_context(|| format!("could not start {}", self.exe.display()))?;
        Ok(())
    }
}

/// Removes what an earlier update left beside this copy.
pub fn cleanup() {
    let Ok(exe) = current() else { return };
    for suffix in [".old", ".new"] {
        let path = beside(&exe, suffix);
        if let Err(error) = remove(&path) {
            // The service may still run an old copy until it restarts.
            tracing::info!("could not remove {}: {error}", path.display());
        }
    }
}

fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Renames `from` to `to`, waiting out a scanner that opened the file a moment ago.
fn rename(from: &Path, to: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "could not rename {} to {}",
                        from.display(),
                        name(to).to_string_lossy()
                    )
                });
            }
        }
    }
}

fn name(path: &Path) -> &OsStr {
    path.file_name().unwrap_or(path.as_os_str())
}

/// Waits up to `timeout` for the process `pid` to exit, and says whether it did.
pub fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    // SAFETY: plain call; a process that is gone already fails to open.
    let Ok(process) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
        return true;
    };
    let ms = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    // SAFETY: the handle came from OpenProcess above and is closed straight after.
    let exited = unsafe { WaitForSingleObject(process, ms) } == WAIT_OBJECT_0;
    // SAFETY: as above.
    let _ = unsafe { CloseHandle(process) };
    exited
}
