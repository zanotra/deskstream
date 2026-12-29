//! Updating this copy for the launcher: checking, downloading and installing each run on a thread
//! of their own, and answer on the launcher's.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use deskstream_launcher::core::{Install, Updater};
use deskstream_update::{Release, Staged, Swapped, Version};

use super::{Core, Post};

#[cfg(windows)]
pub(crate) mod win;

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
                let Some(swapped) = win::install(staged.dir(), ends_service_session)? else {
                    this.state().staged = Some(staged);
                    return Ok(Install::ServiceSession);
                };
                #[cfg(target_os = "macos")]
                let swapped = {
                    // Only Windows has a service to ask.
                    let _ = ends_service_session;
                    staged.swap()?
                };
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
