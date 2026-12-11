use std::{
    ffi::OsStr,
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

use ion_runtime::{Policy, ToolContext, ToolError, ToolOutput};

use super::{super::CAP, capture::Capture};
use crate::{
    ChildEnv,
    process_watch::{Exit, Watch},
    sandbox,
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
    let mut child = spawn(&command, &cwd, env, &ctx.policy)?;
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
    let mut drain: Option<Drain> = None;
    let mut drained = true;
    let mut cleanup = None;
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while reaped.is_none() || out_open || err_open {
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled(), if reason.is_none() && reaped.is_none() => {
                reason = Some("Command cancelled.".to_owned());
                cleanup = group.kill().err();
                if cleanup.is_some() {
                    let _ = child.start_kill();
                }
            }
            expired = async {
                tokio::select! {
                    biased;
                    () = at(deadline), if reason.is_none() => true,
                    _ = poll.tick() => false,
                }
            }, if reaped.is_none() => {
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
                    drain = Some(Drain::new());
                } else if expired {
                    reason = Some(format!("Command timed out after {}s.", timeout.map_or(0.0, |t| t.as_secs_f64())));
                    cleanup = group.kill().err();
                    if cleanup.is_some() {
                        let _ = child.start_kill();
                    }
                }
            }
            read = async {
                let read = async {
                    tokio::select! {
                        n = stdout.read(&mut a), if out_open => (n, false),
                        n = stderr.read(&mut b), if err_open => (n, true),
                    }
                };
                match &mut drain {
                    Some(drain) => drain.next(read).await,
                    None => Some(read.await),
                }
            }, if out_open || err_open => {
                let Some((n, is_stderr)) = read else {
                    drained = false;
                    break;
                };
                let (open, buf) = if is_stderr { (&mut err_open, &b) } else { (&mut out_open, &a) };
                match n {
                    Ok(0) => *open = false,
                    Ok(n) if cleanup.is_none() => {
                        if let Err(err) = capture.push(&buf[..n], is_stderr).await {
                            cleanup = Some(err.to_string());
                            let _ = group.kill();
                        } else if ctx.observes_output() {
                            ctx.report_output(&capture.live());
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        *open = false;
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

struct Drain {
    idle: Instant,
    limit: Instant,
}

impl Drain {
    const IDLE: Duration = Duration::from_millis(100);
    const LIMIT: Duration = Duration::from_secs(1);

    fn new() -> Self {
        let now = Instant::now();
        Self {
            idle: now + Self::IDLE,
            limit: now + Self::LIMIT,
        }
    }

    async fn next(
        &mut self,
        read: impl Future<Output = (io::Result<usize>, bool)>,
    ) -> Option<(io::Result<usize>, bool)> {
        tokio::select! {
            biased;
            () = at(Some(self.limit)) => None,
            out = read => {
                if matches!(out.0, Ok(n) if n > 0) {
                    self.idle = Instant::now() + Self::IDLE;
                }
                Some(out)
            }
            () = at(Some(self.idle)) => None,
        }
    }
}

async fn at(t: Option<Instant>) {
    match t {
        Some(t) if Instant::now() < t => sleep_until(t).await,
        Some(_) => {}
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

fn spawn(command: &str, cwd: &Path, env: &ChildEnv, policy: &Policy) -> Result<Child, ToolError> {
    let mut shells = ["bash", "/bin/sh"].into_iter();
    let mut shell = "/bin/bash";
    loop {
        // The launch seam may hard-refuse (unsupported or uninitializable
        // sandbox); a shell fallback never downgrades the policy.
        let launch = sandbox::launch(OsStr::new(shell), &[], policy, cwd)?;
        let mut cmd = Command::new(launch.program());
        cmd.args(launch.args())
            .arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        env.apply(cmd.as_std_mut());
        cmd.as_std_mut().process_group(0);
        launch.apply(cmd.as_std_mut());
        match cmd.spawn() {
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                shell = shells.next().ok_or(err)?;
            }
            result => return result.map_err(ToolError::from),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncWriteExt, time::advance};

    #[tokio::test(start_paused = true)]
    async fn ready_bytes_reset_idle_but_not_the_hard_limit() {
        let (mut tx, mut rx) = tokio::io::duplex(8);
        let mut buf = [0];
        let mut drain = Drain::new();
        advance(Drain::IDLE).await;
        tx.write_all(b"a").await.unwrap();
        assert!(matches!(
            drain.next(async { (rx.read(&mut buf).await, false) }).await,
            Some((Ok(1), false))
        ));
        assert_eq!(buf, *b"a");

        let at = Instant::now();
        assert!(
            drain
                .next(async { (rx.read(&mut buf).await, false) })
                .await
                .is_none()
        );
        assert!(Instant::now() >= at + Drain::IDLE);

        advance(Drain::LIMIT).await;
        tx.write_all(b"b").await.unwrap();
        assert!(
            drain
                .next(async { (rx.read(&mut buf).await, false) })
                .await
                .is_none()
        );
        assert_eq!(buf, *b"a");
    }
}
