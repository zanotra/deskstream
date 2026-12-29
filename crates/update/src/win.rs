//! Replacing the running `deskstream.exe`. Windows lets a running program's file be renamed but
//! not overwritten, so the old copy moves aside to `<name>.old` and the new one takes its name.
//! The next start deletes the old copy once nothing runs it.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT, MOVEFILE_DELAY_UNTIL_REBOOT,
    MoveFileExW,
};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows::core::{HSTRING, PCWSTR};

use crate::{PLATFORM, Release, Version, download, read_staged, release_key, write_proof};

/// A verified download in a folder of its own, with what proves it. Removed when dropped.
pub struct Staged {
    dir: PathBuf,
}

/// The new copy in the running copy's place, with the old one beside it.
pub struct Swapped {
    exe: PathBuf,
    old: PathBuf,
    /// Held while the swap may still be undone.
    _lock: Option<File>,
}

fn beside(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// The path this copy was started from, also once another copy has its place.
fn current() -> Result<PathBuf> {
    std::env::current_exe().context("could not find DeskStream's executable")
}

fn staging() -> PathBuf {
    std::env::temp_dir().join("deskstream-update")
}

/// Downloads the release to the user's temporary folder and checks it against the signed checksum.
pub fn stage(release: &Release, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<Staged> {
    let dir = staging();
    remove_folder(&dir).with_context(|| format!("could not remove {}", dir.display()))?;
    std::fs::create_dir(&dir).with_context(|| format!("could not create {}", dir.display()))?;
    let staged = Staged { dir };
    download(release, &staged.dir.join(&release.asset), progress)?;
    write_proof(release, &staged.dir)?;
    Ok(staged)
}

impl Staged {
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Err(error) = remove_folder(&self.dir) {
            tracing::warn!("could not remove {}: {error}", self.dir.display());
        }
    }
}

/// Whether this process may put a new copy beside the running one, or needs an administrator to.
pub fn folder_takes_files() -> Result<bool> {
    let exe = current()?;
    match lock(&exe) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(false),
        Err(error) => Err(error).with_context(|| cannot_lock(&exe)),
    }
}

/// Keeps every other installer from `exe` until dropped, which removes the file it leaves.
fn lock(exe: &Path) -> std::io::Result<File> {
    File::options()
        // Creating needs `write`, though the mode below is what opens it.
        .write(true)
        .access_mode(GENERIC_WRITE.0 | DELETE.0)
        .create(true)
        .share_mode(0)
        // The file itself goes when closed, never what a link in its place leads to.
        .custom_flags((FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(beside(exe, ".lock"))
}

fn cannot_lock(exe: &Path) -> String {
    format!(
        "could not start replacing {}, or another update is",
        exe.display()
    )
}

/// Creates `path` in place of whatever has that name: a link there is removed, not written
/// through.
fn create(path: &Path) -> std::io::Result<File> {
    remove(path)?;
    File::options().write(true).create_new(true).open(path)
}

/// Checks the download staged in `dir` again, moves the running copy aside and puts the new one
/// in its place.
pub fn install(dir: &Path) -> Result<Swapped> {
    let exe = current()?;
    let new = beside(&exe, ".new");
    let version = Version::parse(env!("CARGO_PKG_VERSION")).context("this build's version")?;
    let lock = lock(&exe).with_context(|| cannot_lock(&exe))?;
    let copy = read_staged(dir, &release_key(), PLATFORM, &version)?;
    // Closed before the swap, which renames it.
    let swapped = create(&new)
        .and_then(|mut file| {
            file.write_all(&copy)?;
            file.sync_all()
        })
        .with_context(|| format!("could not write {}", new.display()))
        .and_then(|()| swap(exe, &new, lock));
    if swapped.is_err()
        && let Err(error) = remove(&new)
    {
        tracing::warn!("could not remove {}: {error}", new.display());
    }
    swapped
}

fn swap(exe: PathBuf, new: &Path, lock: File) -> Result<Swapped> {
    let old = beside(&exe, ".old");
    remove(&old).with_context(|| format!("could not remove {}", old.display()))?;
    rename(&exe, &old)?;
    if let Err(error) = rename(new, &exe) {
        if let Err(back) = rename(&old, &exe) {
            tracing::error!("{back:#}");
        }
        return Err(error);
    }
    Ok(Swapped {
        exe,
        old,
        _lock: Some(lock),
    })
}

impl Swapped {
    /// The swap an administrator's copy made of this same program.
    pub fn by_administrator() -> Result<Self> {
        let exe = current()?;
        Ok(Self {
            old: beside(&exe, ".old"),
            exe,
            _lock: None,
        })
    }

    /// Has Windows delete the old copy when it next starts: a copy without an administrator's
    /// rights cannot, and this one still runs from it.
    pub fn delete_old_at_restart(&self) -> Result<()> {
        // SAFETY: the path outlives the call; no new name means delete.
        unsafe {
            MoveFileExW(
                &HSTRING::from(self.old.as_os_str()),
                PCWSTR::null(),
                MOVEFILE_DELAY_UNTIL_REBOOT,
            )
        }
        .with_context(|| format!("could not have {} deleted", self.old.display()))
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

/// Removes what an earlier update left behind.
pub fn cleanup() {
    let staging = staging();
    if let Err(error) = remove_folder(&staging) {
        tracing::warn!("could not remove {}: {error}", staging.display());
    }
    let Ok(exe) = current() else { return };
    for suffix in [".old", ".new"] {
        let path = beside(&exe, suffix);
        if let Err(error) = remove(&path) {
            // The service may still run an old copy until it restarts, and one an administrator
            // replaced goes when Windows next starts.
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

fn remove_folder(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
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
