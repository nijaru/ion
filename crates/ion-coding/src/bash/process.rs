use std::{
    future::pending,
    io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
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
    process::{Child, Command},
    time::{Instant, sleep_until},
};

use ion_runtime::{ToolContext, ToolError, ToolOutput};

use super::{super::CAP, capture::Capture};
use crate::{
    ChildEnv,
    process_watch::{Exit, Watch},
};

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
    match tokio::fs::metadata(&cwd).await {
        Ok(meta) if meta.is_dir() => {}
        Err(err)
            if !matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Err(err.into());
        }
        _ => {
            return Err(ToolError::Failed(format!(
                "Working directory does not exist: {}",
                cwd.display()
            )));
        }
    }
    let cap = ctx.byte_budget.min(CAP);
    let mut capture = Capture::new(cap).await?;
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let deadline = timeout
        .map(|n| {
            Instant::now()
                .checked_add(n)
                .ok_or_else(|| ToolError::InvalidArgs("timeout is too large".into()))
        })
        .transpose()?;
    let mut child = spawn(&command, &cwd, env)?;
    let pid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .ok_or_else(|| ToolError::Cleanup("spawned process has no group id".into()))?;
    let pid = Pid::from_raw(pid);
    let mut watch = Watch::new(pid);
    let mut group = Group(Some(pid));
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
    let mut idle = None;
    let mut drain_limit = None;
    let mut drained = true;
    let mut cleanup = None;
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while reaped.is_none() || out_open || err_open {
        tokio::select! {
            () = ctx.cancel.cancelled(), if reason.is_none() && reaped.is_none() => {
                reason = Some("Command cancelled.".to_owned());
                cleanup = group.kill().err();
                if cleanup.is_some() {
                    let _ = child.start_kill();
                }
            }
            () = at(deadline), if reason.is_none() && reaped.is_none() => {
                reason = Some(format!("Command timed out after {}s.", timeout.map_or(0.0, |t| t.as_secs_f64())));
                cleanup = group.kill().err();
                if cleanup.is_some() {
                    let _ = child.start_kill();
                }
            }
            _ = poll.tick(), if reaped.is_none() => {
                let exit = match watch.poll(&mut child) {
                    Ok(exit) => exit,
                    Err(err) => {
                        cleanup = Some(err.to_string());
                        Exit::Running
                    }
                };
                if exit.exited() || cleanup.is_some() {
                    if exit.reaped() {
                        group.0 = None;
                    }
                    let err = group.kill_after_exit(exit.exited()).err();
                    group.0 = None;
                    if err.is_some() || !exit.exited() {
                        let _ = child.start_kill();
                    }
                    cleanup = cleanup.or(err);
                    reaped = Some(child.wait().await);
                    let now = Instant::now();
                    drain_limit = Some(now + Duration::from_secs(1));
                    idle = Some(now + Duration::from_millis(100));
                }
            }
            () = at(drain_limit), if drain_limit.is_some() => {
                drained = false;
                break;
            }
            () = at(idle), if idle.is_some() => {
                drained = false;
                break;
            }
            n = stdout.read(&mut a), if out_open => {
                match n {
                    Ok(0) => out_open = false,
                    Ok(n) if cleanup.is_none() => {
                        if idle.is_some() {
                            idle = Some(Instant::now() + Duration::from_millis(100));
                        }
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
                        if idle.is_some() {
                            idle = Some(Instant::now() + Duration::from_millis(100));
                        }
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
    drop((stdout, stderr));
    if let Some(err) = cleanup {
        return Err(ToolError::Cleanup(err));
    }
    let status = reaped.ok_or_else(|| ToolError::Cleanup("process did not settle".into()))??;
    let (is_error, label) = match &reason {
        Some(reason) => (true, format!("{reason}\n")),
        None if status.success() => (false, String::new()),
        None => (true, format!("Command failed ({status}).\n")),
    };
    let (model_view, capture) = capture
        .finish(drained && reason.is_none(), is_error, &label)
        .await?;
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
        self.kill_after_exit(false)
    }

    fn kill_after_exit(&mut self, exited: bool) -> Result<(), String> {
        if let Some(pid) = self.0 {
            match killpg(pid, Signal::SIGKILL) {
                Ok(()) | Err(Errno::ESRCH) => self.0 = None,
                // Darwin reports EPERM when the group contains only its zombie leader.
                Err(Errno::EPERM) if cfg!(target_vendor = "apple") && exited => self.0 = None,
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

fn spawn(command: &str, cwd: &Path, env: &ChildEnv) -> io::Result<Child> {
    let mut shells = ["bash", "/bin/sh"].into_iter();
    let mut shell = "/bin/bash";
    loop {
        let mut cmd = Command::new(shell);
        cmd.arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        env.apply(cmd.as_std_mut());
        cmd.as_std_mut().process_group(0);
        match cmd.spawn() {
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                shell = shells.next().ok_or(err)?;
            }
            result => return result,
        }
    }
}
