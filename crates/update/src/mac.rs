//! Replacing the running `deskstream.app`. The new bundle is unpacked in a folder beside the old
//! one, so swapping them is two renames on one volume. It must satisfy the running bundle's
//! designated requirement, which is what macOS ties Screen Recording and Accessibility to, so
//! the update keeps them and nothing signed by anyone else gets in.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::{Release, download};

const MOVE_TO_APPLICATIONS: &str =
    "move DeskStream to the Applications folder, open it from there and update again";

/// A verified bundle beside the running one, removed unless it is swapped in.
pub struct Staged {
    bundle: PathBuf,
    work: PathBuf,
    new: PathBuf,
}

/// The new bundle in the running one's place.
pub struct Swapped {
    bundle: PathBuf,
}

/// The running app bundle.
fn bundle() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("could not find DeskStream's executable")?;
    // <bundle>.app/Contents/MacOS/<exe>
    let bundle = exe
        .ancestors()
        .nth(3)
        .filter(|bundle| bundle.extension().is_some_and(|ext| ext == "app"))
        .with_context(|| format!("{} is not inside an app bundle", exe.display()))?;
    // Gatekeeper runs an app opened straight from a download from a read-only copy.
    if bundle
        .components()
        .any(|part| part.as_os_str() == "AppTranslocation")
    {
        bail!(MOVE_TO_APPLICATIONS);
    }
    Ok(bundle.to_owned())
}

/// The folder beside the bundle that an update unpacks into.
fn work(bundle: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(bundle.file_name().unwrap_or_default());
    name.push("-update");
    bundle.with_file_name(name)
}

/// Downloads and unpacks the release beside the running bundle, and checks both its checksum and
/// its signature.
pub fn stage(release: &Release, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<Staged> {
    let bundle = bundle()?;
    let requirement = designated_requirement(&bundle)?;
    let work = work(&bundle);
    remove(&work)?;
    if let Err(error) = std::fs::create_dir(&work) {
        // A copy run from the disk image it came on.
        if error.kind() == std::io::ErrorKind::ReadOnlyFilesystem {
            bail!(MOVE_TO_APPLICATIONS);
        }
        let folder = bundle.parent().unwrap_or(&bundle);
        return Err(cannot_change(folder, error));
    }
    let staged = Staged {
        new: work.join("new").join("deskstream.app"),
        bundle,
        work,
    };
    let zip = staged.work.join("download.zip");
    download(release, &zip, progress)?;
    run(Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&zip)
        .arg(staged.work.join("new")))
    .context("could not unpack the download")?;
    ensure!(
        staged.new.is_dir(),
        "the download has no deskstream.app inside"
    );
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict", "-R"])
        .arg(format!("={requirement}"))
        .arg(&staged.new))
    .context("the new version is not signed by DeskStream's publisher")?;
    Ok(staged)
}

/// The rule a bundle must meet to count as this app, as its signature states it.
fn designated_requirement(bundle: &Path) -> Result<String> {
    let output = Command::new("/usr/bin/codesign")
        .args(["-d", "-r-"])
        .arg(bundle)
        .output()
        .context("could not run codesign")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let requirement = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("designated => "))
        .with_context(|| format!("{} has no designated requirement", bundle.display()))?;
    // An ad-hoc signature names only this build's hash, which no other build has.
    if requirement.starts_with("cdhash ") {
        bail!(
            "this copy of DeskStream is signed for this build only, so it cannot update itself. \
             Download the new version from the release page"
        );
    }
    Ok(requirement.to_owned())
}

fn run(command: &mut Command) -> Result<()> {
    let output = command.output().context("could not run it")?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// Why `path` could not be written to or moved, naming the administrator macOS asks for when the
/// new version is copied there by hand.
fn cannot_change(path: &Path, error: std::io::Error) -> anyhow::Error {
    // Not EPERM, which macOS answers for reasons an administrator does not change.
    let message = if error.raw_os_error() == Some(libc::EACCES) {
        format!(
            "changing {} needs an administrator. Download the new version from the release page and \
             copy it there with an administrator's password",
            path.display()
        )
    } else {
        format!(
            "cannot change {}. Download the new version from the release page",
            path.display()
        )
    };
    anyhow::Error::new(error).context(message)
}

impl Staged {
    /// Moves the running bundle aside and puts the new one in its place.
    pub fn swap(self) -> Result<Swapped> {
        let old = self.work.join("old.app");
        std::fs::rename(&self.bundle, &old).map_err(|error| cannot_change(&self.bundle, error))?;
        if let Err(error) = std::fs::rename(&self.new, &self.bundle) {
            if let Err(back) = std::fs::rename(&old, &self.bundle) {
                tracing::error!("could not put {} back: {back}", self.bundle.display());
            }
            return Err(error)
                .with_context(|| format!("could not replace {}", self.bundle.display()));
        }
        Ok(Swapped {
            bundle: self.bundle.clone(),
        })
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // The old bundle, once swapped out, stays until the next start: this process runs it.
        for path in [self.work.join("new"), self.work.join("download.zip")] {
            if let Err(error) = remove(&path) {
                tracing::warn!("{error:#}");
            }
        }
    }
}

impl Swapped {
    /// Opens the new bundle with `args`, for this copy to quit.
    pub fn relaunch(&self, args: &[OsString]) -> Result<()> {
        run(Command::new("/usr/bin/open")
            .arg("-n")
            .arg(&self.bundle)
            .arg("--args")
            .args(args))
        .with_context(|| format!("could not open {}", self.bundle.display()))
    }
}

/// Removes what an earlier update left beside this bundle.
pub fn cleanup() {
    let Ok(bundle) = bundle() else { return };
    if let Err(error) = remove(&work(&bundle)) {
        tracing::warn!("{error:#}");
    }
}

fn remove(path: &Path) -> Result<()> {
    let result = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match result {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("could not remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Waits up to `timeout` for the process `pid` to exit, and says whether it did.
pub fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: signal 0 only asks whether the process exists.
        let gone = unsafe { libc::kill(pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if gone {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
