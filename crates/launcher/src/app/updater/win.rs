//! Installing a downloaded update on Windows. Where this account cannot write beside the running
//! copy, or the `DeskstreamHost` service runs it, a second process of this same copy does it as an
//! administrator, in one prompt.

use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use deskstream_host::win::service;
use deskstream_host::windows_service::program;
use deskstream_update::Swapped;

/// The administrator's process answers with this when the service hosts a session it may not end.
const SESSION: u8 = 3;
/// And with this when the service did not start on the new copy, nor again on the old one.
const SERVICE_DOWN: u8 = 4;
/// And with this when Windows denies it the files too.
const DENIED: u8 = 5;
/// And with this when Windows ran it without an administrator's rights.
const NOT_ADMINISTRATOR: u8 = 6;

/// Puts the download staged in `dir` in this copy's place, or changes nothing and returns None
/// while the service hosts a session that `ends_session` does not allow ending.
pub(super) fn install(dir: &Path, ends_session: bool) -> Result<Option<Swapped>> {
    let service = service_runs_this_copy()?;
    if service && !ends_session && service::session()?.is_some() {
        return Ok(None);
    }
    if !service {
        match deskstream_update::install(dir) {
            Err(error) if denied(&error) => {
                tracing::info!("asking for an administrator: {error:#}");
            }
            installed => return installed.map(Some),
        }
    }
    let exe = std::env::current_exe().context("could not find DeskStream's executable")?;
    let mut parameters = format!("install-update \"{}\"", dir.display());
    if ends_session {
        parameters.push_str(" --end-session");
    }
    let code = crate::system::run_elevated(&exe, &parameters).with_context(|| {
        format!(
            "updating {} needs an administrator, and Windows could not ask for one",
            exe.display()
        )
    })?;
    match code {
        Some(0) => Swapped::by_administrator().map(Some),
        Some(code) if code == u32::from(SESSION) => Ok(None),
        Some(code) if code == u32::from(SERVICE_DOWN) => bail!(
            "the DeskstreamHost service did not restart and may be stopped. Run `deskstream host \
             service start` as administrator to start it or see why"
        ),
        Some(code) if code == u32::from(DENIED) => bail!(
            "Windows denied access to {} even as an administrator. Its folder's permissions or an \
             antivirus may block it",
            exe.display()
        ),
        Some(code) if code == u32::from(NOT_ADMINISTRATOR) => bail!(
            "updating {} needs an administrator, and Windows did not grant those rights. Run \
             DeskStream as administrator and update again",
            exe.display()
        ),
        Some(code) => bail!(
            "the administrator's copy could not replace {} (exit code {code}). Download the new \
             version from the release page",
            exe.display()
        ),
        None => bail!(
            "updating {} needs an administrator, and Windows' prompt was not approved. Try again \
             and choose Yes",
            exe.display()
        ),
    }
}

/// `deskstream install-update`: the administrator's part of `install`.
pub(crate) fn install_as_administrator(dir: &Path, end_session: bool) -> Result<ExitCode> {
    // Windows can start it with ordinary rights and no prompt, as where UAC is off.
    if !crate::system::is_administrator() {
        return Ok(ExitCode::from(NOT_ADMINISTRATOR));
    }
    let service = service_runs_this_copy()?;
    let swapped = match deskstream_update::install(dir) {
        Err(error) if denied(&error) => {
            tracing::error!("{error:#}");
            return Ok(ExitCode::from(DENIED));
        }
        installed => installed?,
    };
    if service {
        // Asked again just before the service stops: a session may have started since.
        if !end_session {
            let session = service::session();
            if !matches!(session, Ok(None)) {
                swapped.undo()?;
                return session.map(|_| ExitCode::from(SESSION));
            }
        }
        if let Err(error) = service::stop().and_then(|_| service::start()) {
            tracing::error!("the service did not start on the new copy: {error:#}");
            // The service has to host again, whatever kept the new copy from it.
            let stopped = service::stop().map(drop);
            let back = swapped.undo();
            let started = service::start().map(drop);
            let mut code = ExitCode::FAILURE;
            for failed in [stopped, back, started].into_iter().filter_map(Result::err) {
                tracing::error!("could not put the old copy's service back: {failed:#}");
                code = ExitCode::from(SERVICE_DOWN);
            }
            return Ok(code);
        }
    }
    if let Err(error) = swapped.delete_old_at_restart() {
        // It only takes up space, until the next update replaces it.
        tracing::warn!("{error:#}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Whether Windows denied access to a file, which an administrator may have.
fn denied(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Whether the `DeskstreamHost` service runs this copy, and so must restart to run a new one.
fn service_runs_this_copy() -> Result<bool> {
    let info = service::query_status().context("could not ask about the DeskstreamHost service")?;
    if !info.state.is_active() {
        return Ok(false);
    }
    let program = info
        .binary_path
        .as_deref()
        .and_then(program)
        .context("could not read which program the DeskstreamHost service runs")?;
    let this = std::env::current_exe().context("could not find DeskStream's executable")?;
    let full = |path: &Path| {
        std::fs::canonicalize(path).with_context(|| format!("could not find {}", path.display()))
    };
    Ok(full(&program)? == full(&this)?)
}
