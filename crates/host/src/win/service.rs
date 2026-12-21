//! Windows Service (`DeskstreamHost`) management and Session 0 supervisor runtime.
//!
//! Because Windows isolates services in Session 0 where DXGI Desktop Duplication cannot capture an
//! interactive display, the service runs as a lightweight `NT AUTHORITY\SYSTEM` supervisor in
//! Session 0. It watches the active physical console session (`WTSGetActiveConsoleSessionId` and
//! `SERVICE_CONTROL_SESSIONCHANGE`) and runs a `NT AUTHORITY\SYSTEM` worker process
//! (`deskstream host --service-worker`) inside that session on `winsta0\default`. The worker uses
//! `OpenInputDesktop` + `SetThreadDesktop` to follow transitions to `Winlogon` (UAC prompts, lock
//! screens, and sign-in screens) and back.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED,
    ERROR_FAILED_SERVICE_CONTROLLER_CONNECT, ERROR_GEN_FAILURE, ERROR_SERVICE_ALREADY_RUNNING,
    ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS, ERROR_SERVICE_MARKED_FOR_DELETE,
    ERROR_SERVICE_NOT_ACTIVE, HANDLE, HLOCAL, LocalFree, NO_ERROR, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    DuplicateTokenEx, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SecurityImpersonation,
    SetTokenInformation, TOKEN_ADJUST_SESSIONID, TOKEN_ALL_ACCESS, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary, TokenSessionId,
};
use windows::Win32::Storage::FileSystem::DELETE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW,
    QueryServiceConfigW, QueryServiceStatusEx, RegisterServiceCtrlHandlerExW, SC_ACTION,
    SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
    SC_STATUS_PROCESS_INFO, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG,
    SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_QUERY_CONFIG,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STATUS_PROCESS, SERVICE_STOP,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateEventW,
    CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenEventW,
    OpenProcessToken, PROCESS_INFORMATION, ResumeThread, STARTUPINFOW, SYNCHRONIZATION_SYNCHRONIZE,
    SetEvent, TerminateProcess, WaitForMultipleObjects, WaitForSingleObject,
};
use windows_core::{HSTRING, PCWSTR, PWSTR};

use crate::supervisor::{self, Platform};
use crate::windows_service::{
    SERVICE_DESCRIPTION, SERVICE_DISPLAY_NAME, SERVICE_NAME, ServiceConfig, ServiceState,
    owner_sid, service_binary_path, stop_event_name, stop_event_sddl, worker_command_line,
};

/// How long CLI `start`, `stop`, and `uninstall` wait for SCM to finish a state transition.
const SCM_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const SCM_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// How long the Session 0 supervisor waits for a worker to exit after signaling its stop event
/// before forcefully terminating its job object.
const WORKER_GRACEFUL_STOP: Duration = Duration::from_secs(4);
/// Reset failure counter after one day of clean service operation.
const FAILURE_RESET_SECS: u32 = 86_400;

/// Result of installing or updating `DeskstreamHost` in SCM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed,
    Updated { running: bool },
}

/// Snapshot of the `DeskstreamHost` service configuration and runtime state from SCM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceStatusInfo {
    pub state: ServiceState,
    pub pid: Option<u32>,
    pub binary_path: Option<String>,
}

/// Owned SCM or service handle closed automatically on drop.
struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned by `OpenSCManagerW`, `OpenServiceW`, or `CreateServiceW`.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

/// Owned Win32 kernel handle closed automatically on drop.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

// SAFETY: Win32 kernel handles (events, jobs, tokens, process handles) are thread-safe to pass
// between threads and close from any thread.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an open Win32 handle owned exclusively by this wrapper.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Owned security descriptor allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    fn from_sddl(sddl: &str) -> Result<Self> {
        let wide = HSTRING::from(sddl);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `wide` lives across the call and Windows allocates `descriptor` for us.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &wide,
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(|error| anyhow!("could not build security descriptor: {error}"))?;
        Ok(Self(descriptor))
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: `self.0` was allocated by `LocalAlloc` in `ConvertStringSecurityDescriptor*`.
        let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// Thread-safe wrapper for `SERVICE_STATUS_HANDLE`.
struct StatusHandle(SERVICE_STATUS_HANDLE);

// SAFETY: `SERVICE_STATUS_HANDLE` is an opaque SCM token that `SetServiceStatus` accepts from any
// thread in the service process.
unsafe impl Send for StatusHandle {}
unsafe impl Sync for StatusHandle {}

fn win32_is(error: &windows_core::Error, code: WIN32_ERROR) -> bool {
    error.code() == code.to_hresult()
}

fn scm_error(action: &str, error: windows_core::Error) -> anyhow::Error {
    if win32_is(&error, ERROR_ACCESS_DENIED) {
        anyhow!(
            "administrator privileges are required to {action} the {SERVICE_NAME} service; \
             run this command from an elevated terminal (Run as administrator)"
        )
    } else {
        anyhow!("could not {action} the {SERVICE_NAME} service: {error}")
    }
}

fn open_scm(access: u32, action: &str) -> Result<ScHandle> {
    // SAFETY: local SCM with default active services database.
    unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }
        .map(ScHandle)
        .map_err(|error| scm_error(action, error))
}

fn open_service(scm: &ScHandle, access: u32, action: &str) -> Result<Option<ScHandle>> {
    let name = HSTRING::from(SERVICE_NAME);
    // SAFETY: `scm.0` is an open SCM handle and `name` is valid for the call.
    match unsafe { OpenServiceW(scm.0, &name, access) } {
        Ok(handle) => Ok(Some(ScHandle(handle))),
        Err(error) if win32_is(&error, ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
        Err(error) => Err(scm_error(action, error)),
    }
}

fn query_service_process_status(service: &ScHandle) -> Result<SERVICE_STATUS_PROCESS> {
    let mut bytes = [0u8; size_of::<SERVICE_STATUS_PROCESS>()];
    let mut needed = 0u32;
    // SAFETY: `bytes` has exact size `SERVICE_STATUS_PROCESS` and `service.0` is open with
    // `SERVICE_QUERY_STATUS`.
    unsafe {
        QueryServiceStatusEx(
            service.0,
            SC_STATUS_PROCESS_INFO,
            Some(&mut bytes),
            &mut needed,
        )
    }
    .map_err(|error| anyhow!("could not query {SERVICE_NAME} status: {error}"))?;
    // SAFETY: `QueryServiceStatusEx` populated `SERVICE_STATUS_PROCESS` into `bytes`.
    Ok(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<SERVICE_STATUS_PROCESS>()) })
}

fn query_binary_path(service: &ScHandle) -> Option<String> {
    let mut needed = 0u32;
    // SAFETY: first call only retrieves required byte size.
    let _ = unsafe { QueryServiceConfigW(service.0, None, 0, &mut needed) };
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
    let ptr = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
    // SAFETY: `buf` is 8-byte aligned and holds at least `needed` bytes.
    unsafe { QueryServiceConfigW(service.0, Some(ptr), needed, &mut needed) }.ok()?;
    // SAFETY: `QueryServiceConfigW` initialized `QUERY_SERVICE_CONFIGW` and its strings inside
    // `buf`, which lives across the read.
    let path = unsafe { (*ptr).lpBinaryPathName.to_string().ok()? };
    (!path.is_empty()).then_some(path)
}

fn configure_service_metadata(service: &ScHandle) {
    let mut desc_wide: Vec<u16> = SERVICE_DESCRIPTION
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let desc = SERVICE_DESCRIPTIONW {
        lpDescription: PWSTR(desc_wide.as_mut_ptr()),
    };
    // SAFETY: `desc` and `desc_wide` stay alive across `ChangeServiceConfig2W`.
    if let Err(error) = unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_DESCRIPTION,
            Some((&raw const desc).cast::<c_void>()),
        )
    } {
        warn!(%error, "could not set service description");
    }

    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 10_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 30_000,
        },
    ];
    let failure = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: FAILURE_RESET_SECS,
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `failure` and `actions` stay alive across `ChangeServiceConfig2W`.
    if let Err(error) = unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some((&raw const failure).cast::<c_void>()),
        )
    } {
        warn!(%error, "could not configure service recovery actions");
    }
}

/// Installs (or updates) the `DeskstreamHost` Windows Service in SCM.
pub fn install(config: &ServiceConfig) -> Result<InstallOutcome> {
    let binary_path = service_binary_path(config).map_err(|error| anyhow!(error))?;
    let scm = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE, "install")?;
    let name = HSTRING::from(SERVICE_NAME);
    let display = HSTRING::from(SERVICE_DISPLAY_NAME);
    let cmd = HSTRING::from(binary_path.as_str());

    // SAFETY: all string arguments live across the call; `lpServiceStartName = None` selects
    // `NT AUTHORITY\LocalSystem`.
    match unsafe {
        CreateServiceW(
            scm.0,
            &name,
            &display,
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            &cmd,
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    } {
        Ok(handle) => {
            let service = ScHandle(handle);
            configure_service_metadata(&service);
            Ok(InstallOutcome::Installed)
        }
        Err(error) if win32_is(&error, ERROR_SERVICE_EXISTS) => {
            let service = open_service(
                &scm,
                SERVICE_CHANGE_CONFIG | SERVICE_QUERY_STATUS | SERVICE_START,
                "update",
            )?
            .ok_or_else(|| anyhow!("{SERVICE_NAME} disappeared while updating"))?;
            // SAFETY: all string arguments live across `ChangeServiceConfigW`.
            unsafe {
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    &cmd,
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    &display,
                )
            }
            .map_err(|error| scm_error("update", error))?;
            configure_service_metadata(&service);
            let state = query_service_process_status(&service)
                .map(|status| ServiceState::from_win32(status.dwCurrentState.0))
                .unwrap_or(ServiceState::Stopped);
            Ok(InstallOutcome::Updated {
                running: state.is_active(),
            })
        }
        Err(error) if win32_is(&error, ERROR_SERVICE_MARKED_FOR_DELETE) => {
            bail!(
                "{SERVICE_NAME} is marked for deletion from a previous uninstall; close any open \
                 Services window (`services.msc`) and wait a moment before installing again"
            );
        }
        Err(error) => Err(scm_error("install", error)),
    }
}

/// Stops (if running) and removes the `DeskstreamHost` Windows Service.
/// Returns `Ok(false)` when the service is not installed.
pub fn uninstall() -> Result<bool> {
    let scm = open_scm(SC_MANAGER_CONNECT, "uninstall")?;
    let Some(service) = open_service(
        &scm,
        SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE.0,
        "uninstall",
    )?
    else {
        return Ok(false);
    };

    let status = query_service_process_status(&service)?;
    let state = ServiceState::from_win32(status.dwCurrentState.0);
    if state != ServiceState::Stopped {
        send_stop_and_wait(&service)?;
    }

    // SAFETY: `service.0` was opened with `DELETE` access.
    match unsafe { DeleteService(service.0) } {
        Ok(()) => Ok(true),
        Err(error) if win32_is(&error, ERROR_SERVICE_MARKED_FOR_DELETE) => {
            bail!(
                "{SERVICE_NAME} is already marked for deletion; close any Services window \
                 (`services.msc`) for Windows to finish removing it"
            );
        }
        Err(error) => Err(scm_error("uninstall", error)),
    }
}

/// Starts the `DeskstreamHost` Windows Service and waits for it to report `SERVICE_RUNNING`.
/// Returns `Ok(false)` if the service is already running.
pub fn start() -> Result<bool> {
    let scm = open_scm(SC_MANAGER_CONNECT, "start")?;
    let Some(service) = open_service(&scm, SERVICE_START | SERVICE_QUERY_STATUS, "start")? else {
        bail!(
            "{SERVICE_NAME} service is not installed; run `deskstream host service install` \
             (as Administrator) first"
        );
    };

    // SAFETY: `service.0` is open with `SERVICE_START`.
    match unsafe { StartServiceW(service.0, None) } {
        Ok(()) => {}
        Err(error) if win32_is(&error, ERROR_SERVICE_ALREADY_RUNNING) => return Ok(false),
        Err(error) => return Err(scm_error("start", error)),
    }

    let deadline = Instant::now() + SCM_WAIT_TIMEOUT;
    loop {
        let status = query_service_process_status(&service)?;
        match ServiceState::from_win32(status.dwCurrentState.0) {
            ServiceState::Running => return Ok(true),
            ServiceState::Stopped => {
                bail!(
                    "{SERVICE_NAME} stopped during startup (win32 exit code {})",
                    status.dwWin32ExitCode
                );
            }
            _ if Instant::now() >= deadline => {
                bail!("timed out waiting for {SERVICE_NAME} to start");
            }
            _ => std::thread::sleep(SCM_POLL_INTERVAL),
        }
    }
}

/// Stops the `DeskstreamHost` Windows Service and waits for it to report `SERVICE_STOPPED`.
/// Returns `Ok(false)` if the service is already stopped.
pub fn stop() -> Result<bool> {
    let scm = open_scm(SC_MANAGER_CONNECT, "stop")?;
    let Some(service) = open_service(&scm, SERVICE_STOP | SERVICE_QUERY_STATUS, "stop")? else {
        bail!("{SERVICE_NAME} service is not installed");
    };
    send_stop_and_wait(&service)
}

fn send_stop_and_wait(service: &ScHandle) -> Result<bool> {
    let mut ctrl_status = SERVICE_STATUS::default();
    // SAFETY: `service.0` is open with `SERVICE_STOP` and `ctrl_status` is a valid out struct.
    match unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut ctrl_status) } {
        Ok(()) => {}
        Err(error) if win32_is(&error, ERROR_SERVICE_NOT_ACTIVE) => return Ok(false),
        Err(error) => return Err(scm_error("stop", error)),
    }

    let deadline = Instant::now() + SCM_WAIT_TIMEOUT;
    loop {
        let status = query_service_process_status(service)?;
        match ServiceState::from_win32(status.dwCurrentState.0) {
            ServiceState::Stopped => return Ok(true),
            _ if Instant::now() >= deadline => {
                bail!("timed out waiting for {SERVICE_NAME} to stop");
            }
            _ => std::thread::sleep(SCM_POLL_INTERVAL),
        }
    }
}

/// Queries the `DeskstreamHost` service status and configured command line without requiring
/// Administrator privileges.
pub fn query_status() -> Result<ServiceStatusInfo> {
    let scm = open_scm(SC_MANAGER_CONNECT, "query")?;
    let Some(service) = open_service(&scm, SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG, "query")?
    else {
        return Ok(ServiceStatusInfo {
            state: ServiceState::NotInstalled,
            pid: None,
            binary_path: None,
        });
    };
    let status = query_service_process_status(&service)?;
    let state = ServiceState::from_win32(status.dwCurrentState.0);
    let pid = (status.dwProcessId != 0).then_some(status.dwProcessId);
    let binary_path = query_binary_path(&service);
    Ok(ServiceStatusInfo {
        state,
        pid,
        binary_path,
    })
}

/// The client of a session the service hosts, asked over its worker's control pipe. Restarting
/// the service ends that session.
pub fn session() -> Result<Option<String>> {
    use crate::control::{self, Reply, Request};

    let info = query_status()?;
    if !info.state.is_active() {
        return Ok(None);
    }
    let path = info
        .binary_path
        .context("could not read the service's command line")?;
    // A service installed without an owner runs its worker's pipe for SYSTEM.
    let owner = owner_sid(&path).unwrap_or("S-1-5-18");
    // No answer is not idle: a worker started before the service was reinstalled for another
    // owner listens on that owner's pipe.
    match control::request_service(&control::pipe_name_for_owner(Some(owner))?, Request::Status)
        .context("could not ask the service whether it has a session")?
    {
        Reply::Status(report) => Ok(report.session),
        reply => bail!("the service answered a status request with {reply:?}"),
    }
}

/// Lightweight non-privileged query used to detect whether the service already owns hosting.
pub fn query_state() -> Option<ServiceState> {
    query_status().ok().map(|info| info.state)
}

/// Context passed from `run()` into Windows' `service_main` callback, which takes no user data.
struct ServiceRunContext {
    config: ServiceConfig,
    log_path: PathBuf,
}

static RUN_CONTEXT: OnceLock<ServiceRunContext> = OnceLock::new();
static SUPERVISOR_SIGNAL: OnceLock<Arc<SupervisorSignal>> = OnceLock::new();

struct SupervisorSignal {
    status_handle: OnceLock<StatusHandle>,
    stop_requested: AtomicBool,
    checkpoint: AtomicU32,
    wake_event: OwnedHandle,
}

impl SupervisorSignal {
    fn new() -> Result<Self> {
        // Auto-reset unnamed event: wakes the supervisor loop on SCM stop/shutdown/session-change.
        // SAFETY: plain unnamed auto-reset event creation.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .context("could not create supervisor wake event")?;
        Ok(Self {
            status_handle: OnceLock::new(),
            stop_requested: AtomicBool::new(false),
            checkpoint: AtomicU32::new(1),
            wake_event: OwnedHandle(handle),
        })
    }

    fn wake(&self) {
        // SAFETY: `self.wake_event.0` is an open Win32 event handle.
        if let Err(error) = unsafe { SetEvent(self.wake_event.0) } {
            warn!(%error, "could not wake service supervisor");
        }
    }

    fn set_status(
        &self,
        state: SERVICE_STATUS_CURRENT_STATE,
        controls: u32,
        exit_code: u32,
        wait_hint_ms: u32,
    ) {
        let Some(handle) = self.status_handle.get() else {
            return;
        };
        let checkpoint = if state == SERVICE_RUNNING || state == SERVICE_STOPPED {
            0
        } else {
            self.checkpoint.fetch_add(1, Ordering::Relaxed)
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: controls,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: checkpoint,
            dwWaitHint: wait_hint_ms,
        };
        // SAFETY: `handle.0` was returned by `RegisterServiceCtrlHandlerExW` and `status` is valid.
        if let Err(error) = unsafe { SetServiceStatus(handle.0, &status) } {
            warn!(%error, ?state, "SetServiceStatus failed");
        }
    }
}

/// Connects this process to the Windows Service Control Manager (`StartServiceCtrlDispatcherW`)
/// and runs the Session 0 active-console-session supervisor until stopped.
pub fn run(config: ServiceConfig, log_path: PathBuf) -> Result<()> {
    let _ = RUN_CONTEXT.set(ServiceRunContext { config, log_path });

    let mut name_wide: Vec<u16> = SERVICE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name_wide.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];

    // SAFETY: `table` is null-terminated and lives until `StartServiceCtrlDispatcherW` returns
    // after `service_main` completes.
    match unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
        Ok(()) => Ok(()),
        Err(error) if win32_is(&error, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) => {
            bail!(
                "`deskstream host service run` is started by the Windows Service Control Manager; \
                 use `deskstream host service start` to start the service, or `deskstream host` \
                 to run in the foreground"
            );
        }
        Err(error) => Err(anyhow!("StartServiceCtrlDispatcherW failed: {error}")),
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let Some(context) = RUN_CONTEXT.get() else {
        return;
    };
    let _ = crate::cli::init_service_logging(&context.log_path);

    let signal = match SupervisorSignal::new() {
        Ok(signal) => Arc::new(signal),
        Err(error) => {
            warn!("{error:#}");
            return;
        }
    };
    let _ = SUPERVISOR_SIGNAL.set(Arc::clone(&signal));

    let service_name = HSTRING::from(SERVICE_NAME);
    // SAFETY: `service_ctrl_handler` matches `LPHANDLER_FUNCTION_EX` and accesses only static
    // `SUPERVISOR_SIGNAL`.
    let status_handle = match unsafe {
        RegisterServiceCtrlHandlerExW(&service_name, Some(service_ctrl_handler), None)
    } {
        Ok(handle) => handle,
        Err(error) => {
            warn!(%error, "RegisterServiceCtrlHandlerExW failed");
            return;
        }
    };
    let _ = signal.status_handle.set(StatusHandle(status_handle));
    signal.set_status(SERVICE_START_PENDING, 0, NO_ERROR.0, 5_000);

    info!(
        port = context.config.port,
        data_dir = %context.config.data_dir.display(),
        owner_sid = context.config.owner_sid.as_deref().unwrap_or("<system>"),
        "DeskstreamHost service supervisor started"
    );
    signal.set_status(
        SERVICE_RUNNING,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
        NO_ERROR.0,
        0,
    );

    let mut platform = WindowsSupervisor {
        config: &context.config,
        signal: &signal,
        generation: 0,
    };
    if let Err(error) = supervisor::run(&mut platform) {
        warn!("service supervisor failed: {error:#}");
        signal.set_status(SERVICE_STOPPED, 0, ERROR_GEN_FAILURE.0, 0);
        return;
    }

    info!("DeskstreamHost service supervisor stopped");
    signal.set_status(SERVICE_STOPPED, 0, NO_ERROR.0, 0);
}

unsafe extern "system" fn service_ctrl_handler(
    control: u32,
    event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    let Some(signal) = SUPERVISOR_SIGNAL.get() else {
        return NO_ERROR.0;
    };
    match control {
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            info!(control, "received service stop/shutdown control");
            signal.stop_requested.store(true, Ordering::Release);
            signal.set_status(SERVICE_STOP_PENDING, 0, NO_ERROR.0, 10_000);
            signal.wake();
            NO_ERROR.0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            debug!(event_type, "received WTS session change notification");
            signal.wake();
            NO_ERROR.0
        }
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

struct WindowsSupervisor<'a> {
    config: &'a ServiceConfig,
    signal: &'a SupervisorSignal,
    generation: u64,
}

struct RunningWorker {
    process: OwnedHandle,
    job: OwnedHandle,
    stop_event: OwnedHandle,
}

fn normalize_console_session(session: u32) -> Option<u32> {
    // Session 0 has no interactive desktop. UINT_MAX means no console is attached.
    match session {
        0 | u32::MAX => None,
        id => Some(id),
    }
}

impl Platform for WindowsSupervisor<'_> {
    type Worker = RunningWorker;

    fn stopping(&self) -> bool {
        self.signal.stop_requested.load(Ordering::Acquire)
    }

    fn active_session(&self) -> Option<u32> {
        // SAFETY: WTSGetActiveConsoleSessionId takes no arguments.
        normalize_console_session(unsafe { WTSGetActiveConsoleSessionId() })
    }

    fn spawn(&mut self, session: u32) -> Result<RunningWorker> {
        self.generation = self.generation.wrapping_add(1);
        spawn_worker_in_session(session, self.config, self.generation)
    }

    fn stop_gracefully(&mut self, worker: RunningWorker) {
        // SAFETY: the worker owns the open manual-reset event and job handles.
        if let Err(error) = unsafe { SetEvent(worker.stop_event.0) } {
            warn!(%error, "could not signal worker stop event");
        }
        match worker.wait_for_exit(WORKER_GRACEFUL_STOP) {
            Ok(true) => return,
            Ok(false) => warn!("worker did not exit in time, terminating job"),
            Err(error) => warn!(%error, "worker stop wait failed, terminating job"),
        }
        // SAFETY: the job contains this worker and remains open until the final wait.
        if let Err(error) = unsafe { TerminateJobObject(worker.job.0, 1) } {
            warn!(%error, "could not terminate worker job");
        }
        match worker.wait_for_exit(Duration::from_secs(2)) {
            Ok(true) => {}
            Ok(false) => warn!("worker did not exit after job termination"),
            Err(error) => warn!(%error, "could not confirm worker termination"),
        }
    }

    fn wait(&mut self, worker: Option<&RunningWorker>, timeout: Duration) -> Result<()> {
        let wake = self.signal.wake_event.0;
        let wait_ms = wait_millis(timeout);
        let result = if let Some(worker) = worker {
            // SAFETY: both handles remain open for the duration of the wait.
            unsafe { WaitForMultipleObjects(&[wake, worker.process.0], false, wait_ms) }
        } else {
            // SAFETY: the wake event remains open for the duration of the wait.
            unsafe { WaitForSingleObject(wake, wait_ms) }
        };
        if result == WAIT_FAILED {
            return Err(std::io::Error::last_os_error()).context("service supervisor wait failed");
        }
        Ok(())
    }

    fn exited(&self, worker: &RunningWorker) -> Result<bool> {
        // WaitForMultipleObjects returns the lowest signaled index, which may be the wake event.
        if !worker.wait_for_exit(Duration::ZERO)? {
            return Ok(false);
        }
        let mut exit_code = 0;
        // SAFETY: the signaled process handle remains open during the query.
        match unsafe { GetExitCodeProcess(worker.process.0, &mut exit_code) } {
            Ok(()) => warn!(exit_code, "active-session worker exited unexpectedly"),
            Err(error) => warn!(%error, "worker exited but its exit code was unavailable"),
        }
        Ok(true)
    }
}

impl RunningWorker {
    fn wait_for_exit(&self, timeout: Duration) -> Result<bool> {
        // SAFETY: the worker owns an open process handle with SYNCHRONIZE rights.
        match unsafe { WaitForSingleObject(self.process.0, wait_millis(timeout)) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(std::io::Error::last_os_error()).context("worker process wait failed"),
        }
    }
}

fn wait_millis(timeout: Duration) -> u32 {
    // Round up fractional milliseconds to avoid polling at the end of a retry delay.
    timeout
        .as_nanos()
        .div_ceil(1_000_000)
        .min(u128::from(INFINITE - 1)) as u32
}

/// Duplicates this SYSTEM process's token into `session_id` and launches `deskstream.exe host
/// --service-worker` on `winsta0\default`, bound to a `KILL_ON_JOB_CLOSE` job object and a
/// SYSTEM-only global stop event.
fn spawn_worker_in_session(
    session_id: u32,
    config: &ServiceConfig,
    generation: u64,
) -> Result<RunningWorker> {
    let mut process_token = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle; `process_token` is closed by
    // `OwnedHandle`.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_SESSIONID,
            &mut process_token,
        )
    }
    .context("OpenProcessToken failed")?;
    let process_token = OwnedHandle(process_token);

    let mut worker_token = HANDLE::default();
    // SAFETY: `process_token.0` is open with `TOKEN_DUPLICATE`; `worker_token` is owned below.
    unsafe {
        DuplicateTokenEx(
            process_token.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut worker_token,
        )
    }
    .context("DuplicateTokenEx failed")?;
    let worker_token = OwnedHandle(worker_token);

    // SAFETY: `session_id` is a valid `u32` and `worker_token.0` is a primary token owned by SYSTEM.
    unsafe {
        SetTokenInformation(
            worker_token.0,
            TokenSessionId,
            (&raw const session_id).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    }
    .with_context(|| format!("SetTokenInformation(TokenSessionId={session_id}) failed"))?;

    // Job object guarantees the worker never outlives the Session 0 supervisor if it crashes.
    // SAFETY: unnamed job object owned by `job`.
    let job = OwnedHandle(
        unsafe { CreateJobObjectW(None, PCWSTR::null()) }.context("CreateJobObjectW failed")?,
    );
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `limits` matches `JobObjectExtendedLimitInformation` and lives across the call.
    unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast::<c_void>(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .context("SetInformationJobObject failed")?;

    // SYSTEM-only manual-reset stop event in the `Global\` namespace so Session 0 can ask the
    // Session N worker to shut down cleanly without letting unprivileged users signal it.
    let event_name = stop_event_name(std::process::id(), generation);
    let event_sd = SecurityDescriptor::from_sddl(stop_event_sddl())?;
    let event_sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: event_sd.0.0,
        bInheritHandle: false.into(),
    };
    let event_wide = HSTRING::from(event_name.as_str());
    // SAFETY: `event_sa`, `event_sd`, and `event_wide` live across `CreateEventW`.
    let stop_event = OwnedHandle(
        unsafe { CreateEventW(Some(&event_sa), true, false, &event_wide) }
            .with_context(|| format!("CreateEventW({event_name}) failed"))?,
    );

    let cmd_str = worker_command_line(config, &event_name).map_err(|error| anyhow!(error))?;
    let exe_wide = HSTRING::from(config.exe.as_os_str());
    let mut cmd_wide: Vec<u16> = cmd_str.encode_utf16().chain(std::iter::once(0)).collect();
    let mut desktop_wide: Vec<u16> = r"winsta0\default"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop_wide.as_mut_ptr()),
        ..Default::default()
    };
    let mut process_info = PROCESS_INFORMATION::default();

    // Start suspended so we can assign the process to the job object before any user code runs.
    // SAFETY: `exe_wide`, `cmd_wide`, `desktop_wide`, and `startup` live across the call;
    // `cmd_wide` is writable as required by `CreateProcessAsUserW`.
    unsafe {
        CreateProcessAsUserW(
            Some(worker_token.0),
            &exe_wide,
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
            None,
            PCWSTR::null(),
            &startup,
            &mut process_info,
        )
    }
    .with_context(|| format!("CreateProcessAsUserW failed for session {session_id}"))?;

    let process = OwnedHandle(process_info.hProcess);
    let main_thread = OwnedHandle(process_info.hThread);

    // SAFETY: both `job.0` and `process.0` are valid open handles.
    if let Err(error) = unsafe { AssignProcessToJobObject(job.0, process.0) } {
        // SAFETY: `process.0` is not in `job.0` yet, so terminate it directly to avoid leaking it.
        let _ = unsafe { TerminateProcess(process.0, 1) };
        return Err(anyhow!("AssignProcessToJobObject failed: {error}"));
    }

    // SAFETY: `main_thread.0` is the suspended primary thread of the new worker.
    if unsafe { ResumeThread(main_thread.0) } == u32::MAX {
        // SAFETY: terminate the job (and process inside it) if resuming failed.
        let _ = unsafe { TerminateJobObject(job.0, 1) };
        bail!("ResumeThread failed for worker in session {session_id}");
    }

    Ok(RunningWorker {
        process,
        job,
        stop_event,
    })
}

/// Spawns a background thread in the `--service-worker` process that watches the supervisor's
/// named stop event and invokes `on_stop` when the supervisor signals shutdown (or if the event
/// cannot be opened because the supervisor already exited).
pub fn watch_stop_event(name: String, on_stop: impl FnOnce() + Send + 'static) -> Result<()> {
    let event_wide = HSTRING::from(name.as_str());
    // SAFETY: opens the supervisor's existing SYSTEM-only event with SYNCHRONIZE access.
    let handle = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &event_wide) }
        .with_context(|| format!("could not open service stop event {name}"))?;
    let event = OwnedHandle(handle);

    std::thread::Builder::new()
        .name("deskstream-worker-stop".into())
        .spawn(move || {
            // SAFETY: `event` is an open Win32 event handle with SYNCHRONIZE access; accessing via
            // `raw()` ensures the closure captures the `Send` `OwnedHandle` rather than `HANDLE`.
            let waited = unsafe { WaitForSingleObject(event.raw(), INFINITE) };
            if waited == WAIT_OBJECT_0 || waited == WAIT_TIMEOUT {
                info!("service stop event signaled; shutting down worker");
            } else {
                warn!(
                    ?waited,
                    "service stop event wait ended; shutting down worker"
                );
            }
            on_stop();
        })
        .context("could not start service stop watcher thread")?;
    Ok(())
}

#[test]
fn only_interactive_console_sessions_have_workers() {
    assert_eq!(normalize_console_session(0), None);
    assert_eq!(normalize_console_session(u32::MAX), None);
    assert_eq!(normalize_console_session(1), Some(1));
}
