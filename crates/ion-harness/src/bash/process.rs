use std::{
    ffi::OsStr,
    future::pending,
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use nix::unistd::Pid;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Child,
    time::{Instant, sleep_until},
};

use ion_agent::{Policy, ToolContext, ToolError, ToolOutcome, ToolOutput};

use super::{super::CAP, capture::Capture};
use crate::{
    ChildEnv,
    process_watch::{Exit, Group, Watch},
    sandbox,
};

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
                    &worker.policy,
                    workspace.as_deref(),
                    true,
                )?;
                drive(child, capture, timeout, deadline, worker, Some(io)).await
            })
            .await;
    }
    let child = spawn(
        &command,
        &cwd,
        env,
        &ctx.policy,
        workspace.as_deref(),
        false,
    )?;
    drive(child, capture, timeout, deadline, ctx, None).await
}

async fn drive(
    mut child: Child,
    mut capture: Capture,
    timeout: Option<Duration>,
    deadline: Option<Instant>,
    ctx: ToolContext,
    control: Option<ion_agent::CommandIo>,
) -> Result<ToolOutput, ToolError> {
    let pid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .ok_or_else(|| ToolError::Cleanup("spawned process has no group id".into()))?;
    let pid = Pid::from_raw(pid);
    let mut watch = Watch::new(pid);
    let mut group = Group(Some(pid));
    let (input, preview) = control.map(ion_agent::CommandIo::started).unzip();
    let mut stdin = child.stdin.take();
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
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolError::Cleanup("missing stdout pipe".into()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::Cleanup("missing stderr pipe".into()))?;
    // Keep pipe buffers out of the future carried by each shell invocation.
    let mut buffers = vec![0; 2 * 8192];
    let (out_buf, err_buf) = buffers.split_at_mut(8192);
    let mut out_open = true;
    let mut err_open = true;
    let mut reason = None;
    let mut reaped: Option<io::Result<ExitStatus>> = None;
    let mut drain: Option<Drain> = None;
    let mut drained = true;
    let mut cleanup = Vec::new();
    let mut kill = Ok(());
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while reaped.is_none() || out_open || err_open {
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled(), if reason.is_none() && reaped.is_none() => {
                reason = Some((ToolOutcome::Interrupted, "Command cancelled.\n".to_owned()));
                kill = group.kill();
                if kill.is_err() {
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
                        cleanup.push(format!("could not observe shell exit: {err}"));
                        Exit::Running
                    }
                };
                if exit.exited() || !cleanup.is_empty() || kill.is_err() {
                    // A fallback watcher can reap before group cleanup. Probe
                    // for absence, but never signal a potentially reused PGID.
                    if exit.reaped() && let Some(pid) = group.0.take()
                        && nix::sys::signal::killpg(pid, None) != Err(nix::errno::Errno::ESRCH)
                    {
                        cleanup.push("process group exit unconfirmed after reap".into());
                    }
                    if reason.is_none() {
                        kill = group.kill();
                    }
                    if kill.is_err() || !exit.exited() {
                        let _ = child.start_kill();
                    }
                    let waited = child.wait().await;
                    if waited.is_ok() {
                        kill = group.reaped(kill).await;
                    } else {
                        group.0 = None;
                    }
                    if let Err(err) = kill {
                        cleanup.push(format!(
                            "command may still be running; could not confirm exit of process group {pid}: {err}"
                        ));
                    }
                    reaped = Some(waited);
                    drain = Some(Drain::new());
                } else if expired {
                    reason = Some((ToolOutcome::Failure, format!("Command timed out after {}s. Check for partial effects before retrying with a longer timeout_secs.\n", timeout.map_or(0.0, |t| t.as_secs_f64()))));
                    kill = group.kill();
                    if kill.is_err() {
                        let _ = child.start_kill();
                    }
                }
            }
            () = &mut pump, if pumping && reaped.is_none() => pumping = false,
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
                            let _ = group.kill();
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
                        let _ = group.kill();
                    }
                }
            }
        }
    }
    drop((stdout, stderr));
    let status = settled(reaped, cleanup)?;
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
        // A managed command may finish without anyone collecting it. Keep
        // the capture for the journal, not a permanent unclaimed temp path.
        .finish(
            complete,
            outcome != ToolOutcome::Success,
            &label,
            preview.is_none(),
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

fn settled(
    waited: Option<io::Result<ExitStatus>>,
    mut errors: Vec<String>,
) -> Result<ExitStatus, ToolError> {
    // A failed wait says nothing about effects the command already performed.
    match waited {
        Some(Ok(status)) if errors.is_empty() => return Ok(status),
        Some(Ok(_)) => {}
        Some(Err(err)) => errors.push(format!("could not reap shell: {err}")),
        None => errors.push("shell did not settle".into()),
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

fn spawn(
    command: &str,
    cwd: &Path,
    env: &ChildEnv,
    policy: &Policy,
    workspace: Option<&Path>,
    interactive: bool,
) -> Result<Child, ToolError> {
    let mut shells = ["bash", "/bin/sh"].into_iter();
    let mut shell = "/bin/bash";
    loop {
        // The launch seam may hard-refuse (unsupported or uninitializable
        // sandbox); a shell fallback never downgrades the policy.
        let launch = sandbox::launch_in(OsStr::new(shell), &[], policy, cwd, workspace)?;
        let mut cmd = launch.command();
        cmd.arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdin(if interactive {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        env.apply(cmd.as_std_mut());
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

    #[tokio::test]
    async fn successful_group_signal_retains_the_identity_until_reap() {
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = Pid::from_raw(child.id().unwrap() as i32);
        let mut group = Group(Some(pid));
        group.kill().unwrap();
        assert_eq!(group.0, Some(pid));
        assert!(!child.wait().await.unwrap().success());
        group.reaped(Ok(())).await.unwrap();
        assert!(group.0.is_none());
    }

    #[tokio::test]
    async fn denied_cleanup_waits_for_group_disappearance_without_signalling() {
        use nix::errno::Errno;

        // Stand in for a remaining group member while injecting the leader's
        // signal error. It must exit naturally, not be killed by a retry.
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("0.2")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut group = Group(Some(Pid::from_raw(child.id().unwrap() as i32)));
        let (cleanup, status) = tokio::join!(group.reaped(Err(Errno::EPERM)), child.wait());
        assert!(status.unwrap().success());
        assert_eq!(cleanup, Ok(()));
        assert!(group.0.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn surviving_group_is_unconfirmed_even_if_the_signal_succeeded() {
        use nix::errno::Errno;

        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // A group signal can reach the leader but miss another member. Stand
        // in for that survivor, which a post-reap probe must never signal.
        let pid = Pid::from_raw(child.id().unwrap() as i32);
        for signal in [Err(Errno::EPERM), Ok(())] {
            let mut group = Group(Some(pid));
            assert!(group.reaped(signal).await.is_err());
            assert!(group.0.is_none());
            assert!(child.try_wait().unwrap().is_none());
        }
        child.kill().await.unwrap();
    }

    #[test]
    fn lost_shell_exit_is_always_a_cleanup_failure() {
        for errors in [vec![], vec!["group signal denied".to_owned()]] {
            let wait = Err(io::Error::from_raw_os_error(nix::libc::ECHILD));
            let Err(ToolError::Cleanup(msg)) = settled(Some(wait), errors.clone()) else {
                panic!("unconfirmed shell effects must remain unknown");
            };
            assert!(msg.contains("could not reap shell"), "{msg}");
            assert!(errors.iter().all(|err| msg.contains(err)), "{msg}");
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
