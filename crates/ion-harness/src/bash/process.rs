use std::{
    ffi::OsStr,
    future::pending,
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{Instant, sleep_until},
};

use ion_agent::{
    Policy, ToolContext, ToolError, ToolOutcome, ToolOutput,
    process::{Process, Settlement},
};

use super::{super::CAP, capture::Capture, guard::Shell};
use crate::{ChildEnv, sandbox};

pub(super) async fn run(
    command: String,
    cwd: PathBuf,
    timeout: Option<Duration>,
    ctx: ToolContext,
    env: &ChildEnv,
    wait: Option<Duration>,
) -> Result<ToolOutput, ToolError> {
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let is_dir = match tokio::fs::metadata(&cwd).await {
        Ok(meta) => meta.is_dir(),
        Err(err) if err.kind() == io::ErrorKind::NotADirectory => false,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(ToolError::Failed(format!(
                "Working directory does not exist: {}",
                cwd.display()
            )));
        }
        Err(err) => return Err(err.into()),
    };
    if !is_dir {
        return Err(ToolError::Failed(format!(
            "Working directory is not a directory: {}",
            cwd.display()
        )));
    }
    let cap = ctx.byte_budget.min(CAP);
    let capture = Capture::new(cap).await?;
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
    // A session's canonical workspace is part of the execution authority.
    // The tool's configured cwd may narrow that grant, never enlarge it.
    let workspace = ctx.active_tools().map(|_| ctx.cwd.clone());
    if let Some(wait) = wait {
        let env = env.clone();
        let policy = ctx.policy.clone();
        return ctx
            .start_command(wait, move |io| async move {
                let mut worker = ToolContext::new(cwd.clone(), io.stop.clone(), cap);
                worker.policy = policy;
                let child = spawn(
                    &command,
                    &cwd,
                    &env,
                    &worker,
                    deadline,
                    workspace.as_deref(),
                    true,
                )
                .await?;
                drive(child, capture, timeout, deadline, worker, Some(io)).await
            })
            .await;
    }
    let child = spawn(
        &command,
        &cwd,
        env,
        &ctx,
        deadline,
        workspace.as_deref(),
        false,
    )
    .await?;
    drive(child, capture, timeout, deadline, ctx, None).await
}

async fn drive(
    mut child: Shell,
    mut capture: Capture,
    timeout: Option<Duration>,
    deadline: Option<Instant>,
    ctx: ToolContext,
    control: Option<ion_agent::CommandIo>,
) -> Result<ToolOutput, ToolError> {
    let (input, preview) = control.map(ion_agent::CommandIo::started).unzip();
    let (mut stdin, stdout, stderr) = child.pipes();
    // Poll input alongside the pipes. A full stdin must never prevent us
    // draining stdout, handling cancellation or enforcing the deadline.
    let mut pump = std::pin::pin!(async move {
        let Some(mut input) = input else { return };
        while let Some((text, ack)) = input.recv().await {
            let result = match stdin.as_mut() {
                None => Err("stdin is closed".into()),
                Some(_) if text.is_empty() => {
                    stdin.take();
                    Ok(())
                }
                Some(pipe) => {
                    let mut buf = text.as_bytes();
                    let deadline = Duration::from_secs(2);
                    let result = tokio::time::timeout(deadline, pipe.write_all_buf(&mut buf)).await;
                    let written = text.len() - buf.len();
                    match result {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(e)) => Err(format!("{e} after {written} bytes")),
                        Err(_) => Err(format!("Input timed out after {written} bytes")),
                    }
                }
            };
            let _ = ack.send(result);
        }
    });
    let mut pumping = preview.is_some();
    let mut stdout = stdout.ok_or_else(|| ToolError::Cleanup("missing stdout pipe".into()))?;
    let mut stderr = stderr.ok_or_else(|| ToolError::Cleanup("missing stderr pipe".into()))?;
    // Keep pipe buffers out of the future carried by each shell invocation.
    let mut buffers = vec![0; 2 * 8192];
    let (out_buf, err_buf) = buffers.split_at_mut(8192);
    let mut out_open = true;
    let mut err_open = true;
    let mut reason = None;
    let mut reaped = None;
    let mut drain: Option<Drain> = None;
    let mut drained = true;
    let mut cleanup = Vec::new();
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while reaped.is_none() || out_open || err_open {
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled(), if reaped.is_none() => {
                reason = Some((ToolOutcome::Interrupted, "Command cancelled.\n".to_owned()));
            }
            expired = async {
                tokio::select! {
                    biased;
                    () = at(deadline) => true,
                    _ = poll.tick() => false,
                }
            }, if reaped.is_none() => {
                match child.exited() {
                    Ok(false) if !expired => continue,
                    Ok(false) => {
                        reason = Some((ToolOutcome::Failure, format!("Command timed out after {}s. Check for partial effects before retrying with a longer timeout_secs.\n", timeout.map_or(0.0, |t| t.as_secs_f64()))));
                    }
                    Ok(true) => {}
                    Err(err) => cleanup.push(format!("could not observe shell exit: {err}")),
                }
            }
            () = &mut pump, if pumping && reaped.is_none() => {
                pumping = false;
                continue;
            }
            read = async {
                let read = async {
                    tokio::select! {
                        n = stdout.read(out_buf), if out_open => (n, false),
                        n = stderr.read(err_buf), if err_open => (n, true),
                    }
                };
                match &drain {
                    Some(drain) => drain.next(read).await,
                    None => Some(read.await),
                }
            }, if out_open || err_open => {
                let Some((n, is_stderr)) = read else {
                    drained = false;
                    break;
                };
                let (open, buf) = if is_stderr { (&mut err_open, &*err_buf) } else { (&mut out_open, &*out_buf) };
                match n {
                    Ok(0) => *open = false,
                    Ok(n) if cleanup.is_empty() => {
                        if let Err(err) = capture.push(&buf[..n], is_stderr).await {
                            cleanup.push(format!("could not save shell output: {err}"));
                        } else if let Some(report) = &preview {
                            report(capture.live());
                        } else if ctx.observes_output() {
                            ctx.report_output(&capture.live());
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        *open = false;
                        let stream = if is_stderr { "stderr" } else { "stdout" };
                        cleanup.push(format!("could not read shell {stream}: {e}"));
                    }
                }
                if cleanup.is_empty() { continue; }
            }
        }
        if reaped.is_none() {
            reaped = Some(child.finish().await?);
            drain = Some(Drain::new());
        }
    }
    drop((stdout, stderr));
    if !cleanup.is_empty() {
        return Err(ToolError::Cleanup(cleanup.join("; ")));
    }
    let status = reaped.ok_or_else(|| ToolError::Cleanup("shell did not settle".into()))?;
    let complete = drained && reason.is_none();
    let (outcome, label) = match reason {
        Some(stopped) => stopped,
        None if status.success() && preview.is_some() => (
            ToolOutcome::Success,
            "Command exited successfully.\n".into(),
        ),
        None if status.success() => (ToolOutcome::Success, String::new()),
        None => (
            ToolOutcome::Failure,
            format!("Command failed ({status}).\n"),
        ),
    };
    let (model_view, capture, truncated, diagnostic) = capture
        .finish(
            complete,
            outcome != ToolOutcome::Success,
            &label,
            preview.is_some(),
        )
        .await?;
    Ok(ToolOutput {
        model_view,
        capture: Some(capture),
        evidence: ion_session::ToolEvidence::command(ion_session::CommandReceipt {
            id: None,
            exit_code: status.code(),
            diagnostic,
        }),
        truncated,
        outcome,
        ..ToolOutput::default()
    })
}

pub(super) fn settled(result: Settlement) -> Result<ExitStatus, ToolError> {
    let mut errors = Vec::new();
    if let Err(err) = result.cleanup {
        errors.push(format!("command may still be running; {err}"));
    }
    match result.status {
        Ok(status) if errors.is_empty() => return Ok(status),
        Ok(_) => {}
        Err(err) => errors.push(format!("could not reap shell: {err}")),
    }
    Err(ToolError::Cleanup(errors.join("; ")))
}

struct Drain {
    limit: Instant,
}

impl Drain {
    const IDLE: Duration = Duration::from_millis(100);
    const LIMIT: Duration = Duration::from_secs(1);

    fn new() -> Self {
        Self {
            limit: Instant::now() + Self::LIMIT,
        }
    }

    async fn next(
        &self,
        read: impl Future<Output = (io::Result<usize>, bool)>,
    ) -> Option<(io::Result<usize>, bool)> {
        tokio::select! {
            biased;
            () = at(Some(self.limit)) => None,
            out = read => Some(out),
            // Saving the previous chunk consumes the hard deadline, not pipe idle time.
            () = tokio::time::sleep(Self::IDLE) => None,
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

async fn spawn(
    command: &str,
    cwd: &Path,
    env: &ChildEnv,
    ctx: &ToolContext,
    deadline: Option<Instant>,
    workspace: Option<&Path>,
    interactive: bool,
) -> Result<Shell, ToolError> {
    let configure = |cmd: &mut tokio::process::Command| {
        cmd.current_dir(cwd)
            .stdin(if interactive {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        env.apply(cmd.as_std_mut());
    };
    let shell = tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        () = at(deadline) => return Err(ToolError::Failed("Command timed out before launch".into())),
        shell = ion_agent::process::launch(|scope| {
            Shell::spawn(scope, command, cwd, &ctx.policy, workspace, configure)
        }) => shell?,
    };
    shell.ready().await
}

pub(super) fn launch(
    scope: &mut ion_agent::process::Launch,
    command: &str,
    cwd: &Path,
    policy: &Policy,
    workspace: Option<&Path>,
    configure: impl Fn(&mut tokio::process::Command),
) -> Result<Process, ToolError> {
    let mut shells = ["bash", "/bin/sh"].into_iter();
    let mut shell = "/bin/bash";
    loop {
        // The launch seam may hard-refuse (unsupported or uninitializable
        // sandbox); a shell fallback never downgrades the policy.
        let launch = sandbox::launch_in(OsStr::new(shell), &[], policy, cwd, workspace)?;
        let mut cmd = launch.command();
        cmd.arg("-c").arg(command);
        configure(&mut cmd);
        match scope.spawn(&mut cmd) {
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

    #[cfg(target_vendor = "apple")]
    #[tokio::test]
    async fn stopped_while_waiting_for_launch_never_runs_the_command() {
        use std::task::{Context, Waker};

        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path().into(), ion_agent::CancellationToken::new(), 1024);
        let env = ChildEnv::new(vec![], vec![]);
        let mut pending = std::pin::pin!(spawn(
            "echo launched > marker",
            dir.path(),
            &env,
            &ctx,
            None,
            None,
            false
        ));
        ion_agent::process::launch(|_| {
            assert!(
                pending
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            ctx.cancel.cancel();
        })
        .await;
        assert!(matches!(pending.await, Err(ToolError::Cancelled)));
        assert!(!dir.path().join("marker").exists());
    }

    #[test]
    fn lost_shell_exit_is_always_a_cleanup_failure() {
        for denied in [false, true] {
            let result = Settlement {
                status: Err(rustix::io::Errno::CHILD.into()),
                cleanup: if denied {
                    Err(io::Error::other("group signal denied"))
                } else {
                    Ok(())
                },
            };
            let Err(ToolError::Cleanup(msg)) = settled(result) else {
                panic!("unconfirmed shell effects must remain unknown");
            };
            assert!(msg.contains("could not reap shell"), "{msg}");
            assert_eq!(msg.contains("group signal denied"), denied);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn saving_a_chunk_does_not_consume_the_next_pipe_wait() {
        let drain = Drain::new();
        assert!(drain.next(async { (Ok(8), false) }).await.is_some());
        advance(Drain::IDLE).await;
        let eof = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            (Ok(0), false)
        };
        assert!(matches!(drain.next(eof).await, Some((Ok(0), false))));
    }

    #[tokio::test(start_paused = true)]
    async fn ready_bytes_reset_idle_but_not_the_hard_limit() {
        let (mut tx, mut rx) = tokio::io::duplex(8);
        let mut buf = [0];
        let drain = Drain::new();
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
