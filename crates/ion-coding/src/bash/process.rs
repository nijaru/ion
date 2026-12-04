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

pub(super) async fn run(
    command: String,
    cwd: PathBuf,
    timeout: Option<Duration>,
    ctx: ToolContext,
    scrub_env: &[String],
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
    for name in [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
    ]
    .into_iter()
    .chain(scrub_env.iter().map(String::as_str))
    {
        cmd.env_remove(name);
    }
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
            status = child.wait(), if reaped.is_none() => {
                reaped = Some(status);
                cleanup = cleanup.or(group.kill().err());
                drained = Some(Instant::now() + Duration::from_secs(1));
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
