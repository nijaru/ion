use std::{
    future::pending,
    io,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use nix::{
    errno::Errno,
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    time::{Instant, sleep_until},
};

use ion_runtime::{ToolContext, ToolError, ToolOutput};

use super::{super::CAP, capture::Capture};
use crate::ChildEnv;

pub(super) async fn run(
    command: String,
    cwd: PathBuf,
    timeout: Option<Duration>,
    ctx: ToolContext,
    env: &ChildEnv,
) -> Result<ToolOutput, ToolError> {
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let cap = ctx.byte_budget.min(CAP);
    let mut capture = Capture::new(cap).await?;
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    env.apply(cmd.as_std_mut());
    cmd.as_std_mut().process_group(0);
    let deadline = timeout
        .map(|n| {
            Instant::now()
                .checked_add(n)
                .ok_or_else(|| ToolError::InvalidArgs("timeout is too large".into()))
        })
        .transpose()?;
    let mut child = cmd.spawn()?;
    let pid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .ok_or_else(|| ToolError::Cleanup("spawned process has no group id".into()))?;
    let mut group = Group(Some(Pid::from_raw(pid)));
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolError::Cleanup("missing stdout pipe".into()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::Cleanup("missing stderr pipe".into()))?;
    let mut a = [0; 8192];
    let mut b = [0; 8192];
    let mut out_open = true;
    let mut err_open = true;
    let mut reason = None;
    let mut reaped: Option<io::Result<ExitStatus>> = None;
    let mut drained = None;
    let mut cleanup = None;
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while reaped.is_none() || out_open || err_open {
        tokio::select! {
            () = ctx.cancel.cancelled(), if reason.is_none() && reaped.is_none() => {
                reason = Some("Command cancelled.");
                cleanup = group.kill().err();
                if cleanup.is_some() {
                    let _ = child.start_kill();
                }
            }
            () = at(deadline), if reason.is_none() && reaped.is_none() => {
                reason = Some("Command timed out.");
                cleanup = group.kill().err();
                if cleanup.is_some() {
                    let _ = child.start_kill();
                }
            }
            _ = poll.tick(), if reaped.is_none() => {
                let exited = match exited(pid) {
                    Ok(exited) => exited,
                    Err(err) => {
                        cleanup = Some(err.to_string());
                        false
                    }
                };
                if exited || cleanup.is_some() {
                    let err = group.kill().err().filter(|_| !exited || !only_exited_leader(pid));
                    group.0 = None;
                    if err.is_some() || !exited {
                        let _ = child.start_kill();
                    }
                    cleanup = cleanup.or(err);
                    reaped = Some(child.wait().await);
                    drained = Some(Instant::now() + Duration::from_secs(1));
                }
            }
            () = at(drained) => {
                return Err(ToolError::Cleanup("process pipes remained open after group termination".into()));
            }
            n = stdout.read(&mut a), if out_open => {
                match n {
                    Ok(0) => out_open = false,
                    Ok(n) if cleanup.is_none() => {
                        if let Err(err) = capture.push(&a[..n], false).await {
                            cleanup = Some(err.to_string());
                            let _ = group.kill();
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        out_open = false;
                        cleanup = Some(e.to_string());
                        let _ = group.kill();
                    }
                }
            }
            n = stderr.read(&mut b), if err_open => {
                match n {
                    Ok(0) => err_open = false,
                    Ok(n) if cleanup.is_none() => {
                        if let Err(err) = capture.push(&b[..n], true).await {
                            cleanup = Some(err.to_string());
                            let _ = group.kill();
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        err_open = false;
                        cleanup = Some(e.to_string());
                        let _ = group.kill();
                    }
                }
            }
        }
    }
    if let Some(err) = cleanup {
        return Err(ToolError::Cleanup(err));
    }
    let status = reaped.ok_or_else(|| ToolError::Cleanup("process did not settle".into()))??;
    let (is_error, label) = match reason {
        Some(reason) => (true, format!("{reason}\n")),
        None if status.success() => (false, String::new()),
        None => (true, format!("Command failed ({status}).\n")),
    };
    let model_view = capture.preview(is_error, &label);
    let capture = capture.finish(reason.is_none()).await?;
    Ok(ToolOutput {
        model_view,
        capture: Some(capture),
        is_error,
        ..ToolOutput::default()
    })
}

async fn at(t: Option<Instant>) {
    match t {
        Some(t) => sleep_until(t).await,
        None => pending().await,
    }
}

struct Group(Option<Pid>);

impl Group {
    fn kill(&mut self) -> Result<(), String> {
        if let Some(pid) = self.0 {
            match killpg(pid, Signal::SIGKILL) {
                Ok(()) | Err(Errno::ESRCH) => self.0 = None,
                Err(err) => return Err(err.to_string()),
            }
        }
        Ok(())
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

// Keep the leader waitable until the final group signal has been sent.
#[allow(unsafe_code)]
fn exited(pid: i32) -> io::Result<bool> {
    use nix::libc::{P_PID, WEXITED, WNOHANG, WNOWAIT, id_t, siginfo_t, waitid};

    let mut info = std::mem::MaybeUninit::<siginfo_t>::zeroed();
    // waitid requires writable siginfo storage and may leave it zeroed with WNOHANG.
    let rc = unsafe {
        waitid(
            P_PID,
            pid as id_t,
            info.as_mut_ptr(),
            WEXITED | WNOHANG | WNOWAIT,
        )
    };
    if rc == 0 {
        Ok(unsafe { info.assume_init().si_pid() } != 0)
    } else {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn only_exited_leader(pid: i32) -> bool {
    // Darwin reports EPERM for a group that contains only its zombie leader.
    let mut pids = [0_i32; 2];
    let n = unsafe {
        nix::libc::proc_listpgrppids(pid, pids.as_mut_ptr().cast(), size_of_val(&pids) as i32)
    };
    n == 1 && pids[0] == pid
}

#[cfg(not(target_os = "macos"))]
fn only_exited_leader(_: i32) -> bool {
    false
}
