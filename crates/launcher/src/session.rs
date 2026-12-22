//! Each session runs as a child `deskstream connect` process of this same executable.
//!
//! On Windows, a session's keyboard hook never fires inside the launcher's process once its
//! window is in front, so running in a child process gives every key to the session. On macOS,
//! running the session in its own process keeps AppKit's Metal window and event tap separate from
//! the window event loop.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};

use anyhow::{Context, Result, bail};
use deskstream_client::Report;

/// A session's `deskstream connect` child process, started and not yet ended.
pub struct Running {
    child: Child,
}

/// Ends the session the way its Disconnect shortcut does, so the device sees an ordinary end,
/// with its lock and kept displays as usual. Dropping it does the same.
pub struct Disconnect(#[allow(dead_code, reason = "closed by dropping it")] ChildStdin);

impl Disconnect {
    pub fn send(self) {
        drop(self);
    }
}

/// Starts a session with `host`. The session reads its standard input only to see it close.
pub fn start(data_dir: Option<&Path>, host: &str) -> Result<(Running, Disconnect)> {
    let program = std::env::current_exe().context("could not find the DeskStream executable")?;
    let mut command = Command::new(&program);
    command
        .args(deskstream_client::cli::launcher_session(data_dir, host))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        // Keep the session's window as the only window that opens.
        command.creation_flags(CREATE_NO_WINDOW.0);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("could not start {}", program.display()))?;
    #[cfg(windows)]
    win::attach_child(&child);
    let stdin = child
        .stdin
        .take()
        .context("the session's standard input was not captured")?;
    Ok((Running { child }, Disconnect(stdin)))
}

impl Running {
    /// Waits for the session to end, logging what the session logs.
    pub fn wait(mut self) -> Result<Report> {
        let child = &mut self.child;
        let stderr = child
            .stderr
            .take()
            .context("the session's log was not captured")?;
        // Drained as it comes: a full pipe would stall the session, keyboard hook and all.
        let log = std::thread::Builder::new()
            .name("deskstream-session-log".into())
            .spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    tracing::info!(target: "session", "{line}");
                }
            })
            .context("could not start the session's log thread")?;
        let mut report = String::new();
        child
            .stdout
            .take()
            .context("the session's report was not captured")?
            .read_to_string(&mut report)
            .context("could not read how the session ended")?;
        let status = child.wait().context("could not wait for the session")?;
        // The log ends with the process; a panicked thread lost only log lines.
        let _ = log.join();
        let report = report.trim();
        if report.is_empty() {
            bail!(
                "the session ended ({status}) without saying how; the launcher's log has its output"
            );
        }
        serde_json::from_str::<Result<Report, String>>(report)
            .with_context(|| format!("the session ended ({status}) with an unreadable report"))?
            .map_err(anyhow::Error::msg)
    }
}

#[cfg(windows)]
mod win {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::sync::OnceLock;

    use anyhow::{Context, Result};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

    pub fn attach_child(child: &Child) {
        let assigned = job().and_then(|job| {
            // SAFETY: the handle is the child's, open for as long as `child` lives.
            unsafe { AssignProcessToJobObject(job, HANDLE(child.as_raw_handle())) }
                .context("could not add it to the launcher's job")
        });
        if let Err(error) = assigned {
            // Unassigned, the session still ends when the launcher does, once its stdin closes.
            tracing::warn!("{error:#}");
        }
        // The user just clicked Connect here, so this process may hand the foreground on; without
        // it the session's window could open behind the launcher, away from the keyboard.
        // SAFETY: plain call with the child's process id.
        if let Err(error) = unsafe { AllowSetForegroundWindow(child.id()) } {
            tracing::debug!("could not hand the foreground to the session: {error}");
        }
    }

    /// The job that ends every session when the launcher's process ends, however it ends.
    fn job() -> Result<HANDLE> {
        // Process-wide: the handle stays open until the process ends, which closes it and so
        // kills the job's processes.
        static JOB: OnceLock<usize> = OnceLock::new();
        if let Some(&job) = JOB.get() {
            return Ok(HANDLE(job as *mut _));
        }
        // SAFETY: plain call; no name and default security.
        let job = unsafe { CreateJobObjectW(None, None) }.context("could not create a job")?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the structure matches the information class and outlives the call.
        unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        }
        .context("could not set the job to end its sessions")?;
        // Sessions start one at a time on the event loop's say, so two never race here.
        Ok(HANDLE(*JOB.get_or_init(|| job.0 as usize) as *mut _))
    }
}
