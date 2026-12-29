//! Updating this copy for the launcher: checking, downloading and installing each run on a thread
//! of their own, and answer on the launcher's.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use deskstream_launcher::core::{Install, Updater};
use deskstream_update::{Release, Staged, Swapped, Version};

use super::{Core, Post};

#[derive(Default)]
struct State {
    /// The newer release the last check found.
    release: Option<Release>,
    staged: Option<Staged>,
    swapped: Option<Swapped>,
}

#[derive(Clone)]
pub(super) struct Releases {
    post: Post,
    data_dir: Option<PathBuf>,
    state: Arc<Mutex<State>>,
}

impl Releases {
    pub(super) fn new(post: Post, data_dir: Option<PathBuf>) -> Self {
        Self {
            post,
            data_dir,
            state: Arc::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Each holder leaves the state whole, so a panic elsewhere cannot have broken it.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `work` on a thread of its own and hands its answer to `answer` on the launcher's.
    fn spawn<T: Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce(&Self) -> Result<T> + Send + 'static,
        answer: fn(&mut Core, Result<T>),
    ) {
        let this = self.clone();
        let started = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let result = work(&this);
                this.post.send(move |core| answer(core, result));
            });
        if let Err(error) = started {
            let error = anyhow::Error::new(error).context(format!("could not start {name}"));
            self.post.send(move |core| answer(core, Err(error)));
        }
    }
}

impl Updater for Releases {
    fn check(&self) {
        self.spawn(
            "deskstream-update-check",
            |this| {
                let release = deskstream_update::check()?;
                let version = release.as_ref().map(|release| release.version.clone());
                this.state().release = release;
                Ok(version)
            },
            |core, newer| core.checked(newer),
        );
    }

    fn download(&self, version: &Version) {
        let version = version.clone();
        self.spawn(
            "deskstream-update-download",
            move |this| {
                let release = this
                    .state()
                    .release
                    .clone()
                    .filter(|release| release.version == version)
                    .with_context(|| format!("version {version} is no longer offered"))?;
                let mut shown = None;
                let staged = deskstream_update::stage(&release, &mut |done, total| {
                    // A step per percent, or per megabyte when the size is unknown.
                    let step = total.map_or(done / 1_000_000, |total| done * 100 / total.max(1));
                    if shown != Some(step) {
                        shown = Some(step);
                        this.post.send(move |core| core.downloading(done, total));
                    }
                })?;
                this.state().staged = Some(staged);
                Ok(())
            },
            |core, downloaded| core.downloaded(downloaded),
        );
    }

    fn install(&self, ends_service_session: bool) {
        self.spawn(
            "deskstream-update-install",
            move |this| {
                let staged = this
                    .state()
                    .staged
                    .take()
                    .context("nothing is downloaded")?;
                #[cfg(windows)]
                let service = service_runs_this_copy()?;
                #[cfg(windows)]
                if service
                    && !ends_service_session
                    && deskstream_host::win::service::session()?.is_some()
                {
                    this.state().staged = Some(staged);
                    return Ok(Install::ServiceSession);
                }
                let swapped = staged.swap()?;
                #[cfg(windows)]
                let swapped = if service {
                    restart_service(swapped, ends_service_session)?
                } else {
                    swapped
                };
                // Only Windows has a service to ask.
                #[cfg(not(windows))]
                let _ = ends_service_session;
                this.state().swapped = Some(swapped);
                Ok(Install::Done)
            },
            |core, installed| core.installed(installed),
        );
    }

    fn relaunch(&self) -> Result<()> {
        let state = self.state();
        let swapped = state.swapped.as_ref().context("nothing is installed")?;
        let mut args: Vec<OsString> = vec![
            "--updated-from".into(),
            std::process::id().to_string().into(),
        ];
        if let Some(dir) = &self.data_dir {
            args.extend(["--data-dir".into(), dir.into()]);
        }
        swapped.relaunch(&args)
    }
}

/// Whether the `DeskstreamHost` service runs this copy, and so must restart to run a new one.
#[cfg(windows)]
fn service_runs_this_copy() -> Result<bool> {
    use deskstream_host::win::service;
    use deskstream_host::windows_service::program;

    let info = match service::query_status() {
        Ok(info) => info,
        Err(error) => {
            tracing::warn!("could not ask whether the service runs this copy: {error:#}");
            return Ok(false);
        }
    };
    let this = std::env::current_exe().context("could not find DeskStream's executable")?;
    let same = |path: &std::path::Path| std::fs::canonicalize(path).ok();
    Ok(info.state.is_active()
        && info
            .binary_path
            .as_deref()
            .and_then(program)
            .is_some_and(|program| same(&program).is_some() && same(&program) == same(&this)))
}

/// Restarts the `DeskstreamHost` service on the new copy, which needs an administrator. Anything
/// short of a restart puts the old copy back.
#[cfg(windows)]
fn restart_service(swapped: Swapped, ends_service_session: bool) -> Result<Swapped> {
    // Run by the new copy, so later versions must keep accepting these arguments.
    let command = if ends_service_session {
        "host service restart --end-session"
    } else {
        // Refuses if a session started since the launcher asked.
        "host service restart"
    };
    let failure = match crate::system::run_elevated(swapped.exe(), command) {
        Ok(Some(0)) => return Ok(swapped),
        Ok(Some(code)) => anyhow::anyhow!(
            "the DeskstreamHost service did not restart (exit code {code}) and may be stopped. Run \
             `deskstream host service start` as administrator to start it or see why"
        ),
        Ok(None) => anyhow::anyhow!(
            "updating needs an administrator to restart the DeskstreamHost service. Try again and \
             approve the prompt"
        ),
        Err(error) => error,
    };
    swapped.undo().with_context(|| format!("{failure:#}"))?;
    Err(failure)
}
