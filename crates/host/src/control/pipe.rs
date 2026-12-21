//! The control channel on Windows: a named pipe, named after the owning user, owned either by
//! that user or by `NT AUTHORITY\SYSTEM` (when running as the Windows Service), whose DACL allows
//! only that user (and `SYSTEM` in service mode) and which refuses connections from other
//! machines. Any account can make a pipe of any free name, so both ends check the owner before
//! trusting one, and requests let the pipe's server learn who asks but not act as them.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::time::{Duration, Instant};

use deskstream_net::host::Host;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tracing::debug;
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_BUSY, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_core::{HSTRING, PWSTR};

use super::pipe_policy::{
    SYSTEM_SID, is_trusted_pipe_owner, pipe_name_for_sid, pipe_sddl, validate_sid,
};
use super::{ControlError, HostInfo, Reply, Request, answer, exchange, io_error};

/// How long a request waits while the host is busy answering another.
const BUSY_WAIT: Duration = Duration::from_secs(2);

/// The string SID of the account running this process.
pub fn current_user_sid() -> Result<String, ControlError> {
    user_sid().map_err(io_error("the user's SID"))
}

/// The pipe of the user running this process: `\\.\pipe\deskstream-host-<SID>`.
pub fn pipe_name() -> Result<String, ControlError> {
    Ok(pipe_name_for_sid(&current_user_sid()?))
}

/// The pipe for `owner_sid` when set (used by the SYSTEM service worker), or for the current
/// user otherwise.
pub fn pipe_name_for_owner(owner_sid: Option<&str>) -> Result<String, ControlError> {
    match owner_sid {
        Some(sid) => {
            validate_sid(sid).map_err(|reason| io_error(sid)(io::Error::other(reason)))?;
            Ok(pipe_name_for_sid(sid))
        }
        None => pipe_name(),
    }
}

fn user_sid() -> io::Result<String> {
    // SAFETY: the token handle is closed by its owner below; the buffer is sized by the first
    // call and holds the TOKEN_USER the second call writes, whose SID points inside it.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let _closer = Closer(token);
        let mut size = 0u32;
        // Fails with the size needed, which is all this call is for.
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        )?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        sid_text(user.User.Sid)
    }
}

/// # Safety
/// `sid` must point to a valid SID.
unsafe fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: the caller's SID is valid; the string is allocated for us and freed here.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
        let sid = text.to_string().map_err(io::Error::other);
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        sid
    }
}

/// The account that owns the open pipe `pipe`.
fn owner(pipe: &File) -> io::Result<String> {
    let mut sid = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the handle is open for reading, which includes reading its owner. The owner SID
    // points into the descriptor, which is read before it is freed.
    unsafe {
        GetSecurityInfo(
            HANDLE(pipe.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut sid),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()?;
        let owner = sid_text(sid);
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        owner
    }
}

struct Closer(HANDLE);

impl Drop for Closer {
    fn drop(&mut self) {
        // SAFETY: the handle is open and owned here. Nothing to do if closing fails.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// A security descriptor for the pipe, freed when dropped.
struct Descriptor(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is written once when made and only read after, by any thread.
unsafe impl Send for Descriptor {}
unsafe impl Sync for Descriptor {}

impl Descriptor {
    /// This account as the owner, which an administrator's token would otherwise make the
    /// Administrators group, and a protected DACL granting full access only to this account and
    /// (when the SYSTEM service serves a user) `allowed_user_sid`.
    fn for_user(allowed_user_sid: Option<&str>) -> io::Result<Self> {
        let sid = user_sid()?;
        let sddl = pipe_sddl(&sid, allowed_user_sid).map_err(io::Error::other)?;
        Self::new(&sddl)
    }

    fn new(sddl: &str) -> io::Result<Self> {
        let sddl = HSTRING::from(sddl);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the string lives across the call, which allocates the descriptor for us.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &sddl,
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
        }
        Ok(Self(descriptor))
    }

    fn create(&self, name: &str, first: bool) -> io::Result<NamedPipeServer> {
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        };
        // SAFETY: the attributes and the descriptor they point to outlive the call.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, (&raw mut attributes).cast::<c_void>())
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated by LocalAlloc in the conversion and is freed once.
        let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

pub struct Listener {
    name: String,
    security: Descriptor,
    first: NamedPipeServer,
}

/// Creates the host's pipe for the current user, refusing when a host already has it or another
/// account took its name. Must run inside a tokio runtime.
pub fn bind(name: &str) -> Result<Listener, ControlError> {
    bind_for_user(name, None)
}

/// Creates the host's pipe, granting access to the current account and, when set,
/// `allowed_user_sid` (used when the Windows Service running as SYSTEM binds the owning user's
/// control pipe). Must run inside a tokio runtime.
pub fn bind_for_user(name: &str, allowed_user_sid: Option<&str>) -> Result<Listener, ControlError> {
    let security = Descriptor::for_user(allowed_user_sid).map_err(io_error(name))?;
    let first = match security.create(name, true) {
        Ok(first) => first,
        // The name is taken: by a trusted host (this user or SYSTEM), or by another account.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Err(match connect_trusted(name, allowed_user_sid) {
                Ok(_) => ControlError::AlreadyRunning,
                Err(ControlError::NotRunning) => io_error(name)(error),
                Err(other) => other,
            });
        }
        Err(error) => return Err(io_error(name)(error)),
    };
    Ok(Listener {
        name: name.to_owned(),
        security,
        first,
    })
}

pub async fn serve(listener: Listener, host: Host, info: HostInfo) {
    let Listener {
        name,
        security,
        first: mut server,
    } = listener;
    loop {
        let connected = server.connect().await;
        // The next instance exists before this one can close, so the name never lapses for
        // another account to take, nor does a request find no pipe.
        let next = match security.create(&name, false) {
            Ok(next) => next,
            Err(error) => {
                tracing::warn!(%error, "the control pipe stopped taking requests");
                return;
            }
        };
        let client = std::mem::replace(&mut server, next);
        match connected {
            Ok(()) => {
                let host = host.clone();
                let info = info.clone();
                tokio::spawn(async move {
                    if let Err(error) = answer(client, &host, &info).await {
                        debug!(%error, "control connection failed");
                    }
                });
            }
            Err(error) => debug!(%error, "control pipe failed to connect"),
        }
    }
}

/// Sends one request to the running host and waits for its reply.
pub fn request(name: &str, request: Request) -> Result<Reply, ControlError> {
    let pipe = connect_trusted(name, None)?;
    exchange(pipe, &request, name)
}

/// Sends one request to the Windows Service's worker, refusing a pipe a signed-in user's host
/// made under the same name.
pub fn request_service(name: &str, request: Request) -> Result<Reply, ControlError> {
    let pipe = open(name)?;
    if owner(&pipe).map_err(io_error(name))? != SYSTEM_SID {
        return Err(ControlError::Impostor(name.to_owned()));
    }
    exchange(pipe, &request, name)
}

/// Opens the host's pipe, waiting while the host answers someone else, and verifies its owner is
/// either the owning user or `NT AUTHORITY\SYSTEM`.
fn connect_trusted(name: &str, expected_user_sid: Option<&str>) -> Result<File, ControlError> {
    let pipe = open(name)?;
    let current = user_sid().map_err(io_error("the user's SID"))?;
    let expected = expected_user_sid.unwrap_or(&current);
    let actual_owner = owner(&pipe).map_err(io_error(name))?;
    if is_trusted_pipe_owner(&actual_owner, expected, &current) {
        Ok(pipe)
    } else {
        Err(ControlError::Impostor(name.to_owned()))
    }
}

/// Opens a host's pipe, waiting while the host answers someone else.
fn open(name: &str) -> Result<File, ControlError> {
    let started = Instant::now();
    let pipe = loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            // The server may learn who connects but not act as them: a pipe made by another
            // account would otherwise get this user's rights for as long as it holds the client.
            .security_qos_flags(SECURITY_IDENTIFICATION.0)
            .open(name)
        {
            Ok(pipe) => break pipe,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ControlError::NotRunning);
            }
            // This user's host lets this user in, so a pipe that does not was made by another.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(ControlError::Impostor(name.to_owned()));
            }
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32)
                    && started.elapsed() < BUSY_WAIT =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(io_error(name)(error)),
        }
    };
    Ok(pipe)
}

#[cfg(test)]
mod tests {
    use super::super::testing;
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn pair_and_status_over_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!(r"{}-test-{}", pipe_name().unwrap(), std::process::id());
        let (host, info) = testing::host(dir.path());
        let listener = bind(&name).unwrap();
        tokio::spawn(serve(listener, host.clone(), info));
        assert!(matches!(bind(&name), Err(ControlError::AlreadyRunning)));
        testing::round_trip(&host, move |sent| request(&name, sent).unwrap()).await;
    }

    /// Another account's pipe stands in for one this user may not open.
    #[tokio::test]
    async fn a_pipe_this_user_cannot_open_is_an_impostor() {
        let name = format!(r"{}-impostor-{}", pipe_name().unwrap(), std::process::id());
        let _impostor = Descriptor::new("D:P").unwrap().create(&name, true).unwrap();
        assert!(matches!(
            request(&name, Request::Status),
            Err(ControlError::Impostor(_))
        ));
        assert!(matches!(bind(&name), Err(ControlError::Impostor(_))));
    }

    #[test]
    fn a_missing_host_is_not_running() {
        let name = format!(r"{}-absent-{}", pipe_name().unwrap(), std::process::id());
        assert!(matches!(
            request(&name, Request::Status),
            Err(ControlError::NotRunning)
        ));
    }
}
