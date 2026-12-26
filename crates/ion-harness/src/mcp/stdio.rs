use std::{
    ffi::{OsStr, OsString},
    future::poll_fn,
    path::PathBuf,
    pin::Pin,
    process::Stdio as Pipe,
    task::Poll,
    time::Duration,
};

use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    task::JoinHandle,
    time::timeout,
};

use ion_agent::Policy;

use super::{
    client::{FRAME_LIMIT, Fault, Reply, decode, encode},
    config,
};
use crate::ChildEnv;
#[cfg(unix)]
use crate::process_watch::Group;

pub(super) struct Stdio {
    // Drop the group guard before the child handle can reap the leader.
    #[cfg(unix)]
    group: Group,
    /// Set when the fallback watcher reaped the leader via `try_wait`: the
    /// numeric PGID may be reused and helper exits are unproven.
    #[cfg(unix)]
    unconfirmed: bool,
    #[cfg(unix)]
    watch: Option<crate::process_watch::Watch>,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    drain: JoinHandle<()>,
}

impl Stdio {
    pub fn new(
        cfg: &config::Stdio,
        env: &[(String, OsString)],
        policy: &Policy,
    ) -> Result<Self, Fault> {
        // A server without an explicit cwd runs in the host cwd, so that is
        // the root it would be able to touch; grant exactly that.
        let root = cfg.cwd.clone().unwrap_or_else(|| PathBuf::from("."));
        let args: Vec<OsString> = cfg.args.iter().map(OsString::from).collect();
        let launch = crate::sandbox::launch(OsStr::new(&cfg.command), &args, policy, &root)
            .map_err(|err| Fault::Transport(format!("could not start MCP subprocess: {err}")))?;
        let mut cmd = launch.command();
        cmd.env_clear()
            .envs(env.iter().cloned())
            .stdin(Pipe::piped());
        if let Some(cwd) = &cfg.cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd
            .spawn()
            .map_err(|_| Fault::Message("could not start MCP subprocess"))?;
        #[cfg(unix)]
        let group = Group(child.id().map(|pid| nix::unistd::Pid::from_raw(pid as i32)));
        #[cfg(unix)]
        let watch = group.0.map(crate::process_watch::Watch::new);
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or(Fault::Message("missing MCP stdout"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or(Fault::Message("missing MCP stderr"))?;
        let drain = tokio::spawn(async move {
            let mut buf = [0; 8192];
            while let Ok(1..) = stderr.read(&mut buf).await {}
        });
        Ok(Self {
            #[cfg(unix)]
            group,
            #[cfg(unix)]
            unconfirmed: false,
            #[cfg(unix)]
            watch,
            child,
            stdin,
            stdout: BufReader::new(stdout),
            drain,
        })
    }

    pub async fn dead(&mut self) -> bool {
        self.exited()
            || poll_fn(|cx| {
                let dead = match Pin::new(&mut self.stdout).poll_fill_buf(cx) {
                    Poll::Ready(Ok(buf)) => buf.is_empty(),
                    Poll::Ready(Err(_)) => true,
                    Poll::Pending => false,
                };
                Poll::Ready(dead)
            })
            .await
    }

    pub async fn exchange(
        &mut self,
        buf: Vec<u8>,
        id: Option<u64>,
        sent: &mut bool,
    ) -> Result<Option<Reply>, Fault> {
        let mut line = Vec::new();
        while self.ready().await {
            line.clear();
            self.frame(&mut line).await?;
            self.receive(&line, None).await?;
        }
        self.send(buf, sent).await?;
        match id {
            Some(id) => self.reply(id).await.map(Some),
            None => Ok(None),
        }
    }

    pub async fn reply(&mut self, id: u64) -> Result<Reply, Fault> {
        let mut line = Vec::new();
        loop {
            line.clear();
            self.frame(&mut line).await?;
            if let Some(reply) = self.receive(&line, Some(id)).await? {
                return Ok(reply);
            }
        }
    }

    async fn ready(&mut self) -> bool {
        poll_fn(|cx| {
            Poll::Ready(matches!(
                Pin::new(&mut self.stdout).poll_fill_buf(cx),
                Poll::Ready(Ok(buf)) if !buf.is_empty()
            ))
        })
        .await
    }

    async fn receive(&mut self, buf: &[u8], id: Option<u64>) -> Result<Option<Reply>, Fault> {
        let frame = decode(buf, id, true)?;
        for pong in frame.pongs {
            self.send(encode(&pong)?, &mut false).await?;
        }
        Ok(frame.reply)
    }

    pub async fn send(&mut self, mut buf: Vec<u8>, sent: &mut bool) -> Result<(), Fault> {
        buf.push(b'\n');
        let stdin = self
            .stdin
            .as_mut()
            .ok_or(Fault::Message("MCP stdin is closed"))?;
        let mut rest = buf.as_slice();
        while !rest.is_empty() {
            let n = stdin.write(rest).await.unwrap_or(0);
            if n == 0 {
                return Err(Fault::Message("MCP subprocess disconnected while writing"));
            }
            rest = &rest[n..];
        }
        *sent = true;
        Ok(())
    }

    async fn frame(&mut self, buf: &mut Vec<u8>) -> Result<(), Fault> {
        // A helper may inherit stdout. After leader exit, give a final
        // buffered reply priority over disconnect without waiting for EOF.
        let mut exited = false;
        loop {
            let chunk = match timeout(Duration::from_millis(100), self.stdout.fill_buf()).await {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(_)) => return Err(Fault::Message("MCP stdout read failed")),
                Err(_) if exited => &[],
                Err(_) => {
                    exited = self.exited();
                    continue;
                }
            };
            if chunk.is_empty() {
                return Err(Fault::Message(
                    "MCP subprocess disconnected before replying",
                ));
            }
            let end = memchr::memchr(b'\n', chunk);
            let n = end.map_or(chunk.len(), |i| i + 1);
            if n > FRAME_LIMIT - buf.len() {
                return Err(Fault::Message("MCP stdio frame exceeds the byte limit"));
            }
            buf.extend_from_slice(&chunk[..n]);
            self.stdout.consume(n);
            if end.is_some() {
                return Ok(());
            }
        }
    }

    #[cfg(not(unix))]
    fn exited(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_some()
    }

    #[cfg(unix)]
    fn exited(&mut self) -> bool {
        let Some(exit) = self
            .watch
            .as_mut()
            .and_then(|watch| watch.poll(&mut self.child).ok())
        else {
            return false;
        };
        if exit.reaped() {
            // Stop tracking the group so a reused numeric PGID is never
            // signalled; cleanup can no longer be proven, so flag it.
            self.group.0 = None;
            self.unconfirmed = true;
        }
        exit.exited()
    }

    pub async fn finish(&mut self) {
        self.stdin.take();
        // Only normal shutdown offers EOF grace. A server flushing its last
        // notifications must not block on a full pipe or delay forced cleanup.
        if timeout(Duration::from_millis(500), self.drain_until_exit())
            .await
            .is_ok()
        {
            return;
        }
        // Keep the group guard armed across both waits, even if shutdown is cancelled.
        #[cfg(unix)]
        if let Some(pid) = self.group.0
            && nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGTERM).is_ok()
        {
            let _ = timeout(Duration::from_secs(2), self.drain_until_exit()).await;
        }
    }

    async fn drain_until_exit(&mut self) {
        let _ = tokio::io::copy(&mut self.stdout, &mut tokio::io::sink()).await;
        #[cfg(unix)]
        if crate::process_watch::Watch::REAPS {
            return;
        }
        while !self.exited() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn close(mut self) -> Result<(), Fault> {
        self.stdin.take();
        #[cfg(unix)]
        let kill = if self.unconfirmed {
            Ok(())
        } else {
            self.group.kill()
        };
        #[cfg(not(unix))]
        let kill = self
            .child
            .start_kill()
            .map_err(|_| Fault::Message("could not kill MCP subprocess"));
        if kill.is_err() {
            let _ = self.child.start_kill();
        }
        let waited = timeout(Duration::from_secs(5), self.child.wait()).await;
        let reaped = matches!(waited, Ok(Ok(_)));
        #[cfg(unix)]
        let kill = if reaped {
            self.group.reaped(kill).await
        } else {
            if waited.is_ok() {
                // A failed wait cannot guarantee that we still own this PGID.
                self.group.0 = None;
            }
            kill
        }
        .map_err(|err| Fault::Transport(format!("MCP process group cleanup unconfirmed: {err}")));
        self.drain.abort();
        let _ = (&mut self.drain).await;
        #[cfg(unix)]
        let unconfirmed = self.unconfirmed;
        #[cfg(not(unix))]
        let unconfirmed = false;
        close_fold(kill, reaped, unconfirmed)
    }
}

/// Folds the kill outcome with the reap outcome: whether the group can still
/// be signalled changes what an operator may safely retry, and a fallback
/// reaped leader leaves group exit unproven, so cleanup must not read as clean.
fn close_fold(kill: Result<(), Fault>, reaped: bool, unconfirmed: bool) -> Result<(), Fault> {
    if !reaped {
        return Err(match kill {
            Err(kill) => {
                Fault::Transport(format!("could not reap MCP subprocess; {}", kill.message()))
            }
            Ok(()) => Fault::Message("could not reap MCP subprocess"),
        });
    }
    if unconfirmed {
        return Err(Fault::Message(
            "MCP subprocess exited; process group cleanup is unconfirmed",
        ));
    }
    kill
}

impl Drop for Stdio {
    fn drop(&mut self) {
        self.drain.abort();
    }
}

pub(super) fn environment(cfg: &config::Stdio, env: &ChildEnv) -> Vec<(String, OsString)> {
    let policy = env.clone().with_allow(&cfg.env_allow);
    let inherited = cfg.env_allow.iter().filter_map(|key| {
        if cfg.env.contains_key(key) || !policy.permits(key.as_ref()) {
            return None;
        }
        std::env::var_os(key).map(|val| (key.clone(), val))
    });
    inherited
        .chain(cfg.env.iter().map(|(key, val)| (key.clone(), val.into())))
        .collect()
}

#[cfg(all(
    test,
    any(
        target_vendor = "apple",
        all(target_os = "linux", not(target_env = "uclibc"))
    )
))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn close_terminates_a_helper_holding_stdout_after_the_server_exits() {
        use std::os::fd::AsFd;
        let cfg = serde_json::from_value(serde_json::json!({
            "command":"/bin/sh", "args":["-c", r#"
                /bin/sleep 30 &
                echo '{"jsonrpc":"2.0","id":1,"result":{"done":true}}'
            "#]
        }))
        .unwrap();
        let mut server = Stdio::new(&cfg, &[], &Policy::default()).unwrap();
        let fd = server
            .stdout
            .get_ref()
            .as_fd()
            .try_clone_to_owned()
            .unwrap();
        let mut pipe = tokio::net::unix::pipe::Receiver::from_owned_fd(fd).unwrap();
        timeout(Duration::from_secs(5), async {
            while !server.exited() {
                tokio::task::yield_now().await;
            }
            assert!(
                matches!(server.reply(1).await.unwrap(), Reply::Result(val) if val["done"] == true)
            );
            server.close().await.unwrap();
            assert_eq!(pipe.read(&mut [0]).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }

    #[test]
    fn the_fallback_fold_reports_unconfirmed_group_cleanup() {
        // A fallback watcher reaping the leader via try_wait cannot prove the
        // group exited, and the PGID must never be signalled again.
        let err = close_fold(Ok(()), true, true).unwrap_err();
        assert!(
            matches!(err, Fault::Message(msg) if msg.contains("unconfirmed")),
            "{err:?}"
        );
        // A proven platform with a successful kill still closes cleanly.
        assert!(close_fold(Ok(()), true, false).is_ok());
        // A failed reap still folds in the kill outcome.
        let err = close_fold(Err(Fault::Message("nope")), false, false).unwrap_err();
        assert!(
            matches!(err, Fault::Transport(ref msg) if msg.contains("could not reap")),
            "{err:?}"
        );
    }

    #[cfg(target_vendor = "apple")]
    #[tokio::test]
    async fn denied_group_signal_requires_proof_the_group_is_gone() -> std::io::Result<()> {
        use nix::{errno::Errno, unistd::Pid};
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/cat")
            .process_group(0)
            .stdin(Pipe::piped())
            .spawn()?;
        let pid = Some(Pid::from_raw(child.id() as i32));
        let denied = Err(Errno::EPERM);
        let mut group = Group(pid);
        assert_eq!(group.reaped(denied).await, denied);
        assert!(group.0.is_none());
        // The final member can disappear after the first signal-zero probe.
        let mut group = Group(pid);
        let (result, waited) = tokio::join!(biased;
            group.reaped(denied),
            async {
                child.stdin.take();
                child.wait()
            }
        );
        waited?;
        assert_eq!(result, Ok(()));
        assert!(group.0.is_none());
        Ok(())
    }
}
