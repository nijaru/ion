use std::{
    ffi::OsString, future::poll_fn, pin::Pin, process::Stdio as Pipe, task::Poll, time::Duration,
};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
    time::timeout,
};

use super::{
    client::{FRAME_LIMIT, Fault, Reply, decode, encode},
    config,
};
use crate::ChildEnv;

pub(super) struct Stdio {
    #[cfg(unix)]
    group: Group,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    drain: JoinHandle<()>,
}

impl Stdio {
    pub fn new(cfg: &config::Stdio, env: &[(String, OsString)]) -> Result<Self, Fault> {
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&cfg.args)
            .env_clear()
            .envs(env.iter().cloned())
            .stdin(Pipe::piped())
            .stdout(Pipe::piped())
            .stderr(Pipe::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &cfg.cwd {
            cmd.current_dir(cwd);
        }
        #[cfg(unix)]
        cmd.as_std_mut().process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|_| Fault("could not start MCP subprocess"))?;
        #[cfg(unix)]
        let group = Group(child.id().map(|pid| nix::unistd::Pid::from_raw(pid as i32)));
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or(Fault("missing MCP stdout"))?;
        let mut stderr = child.stderr.take().ok_or(Fault("missing MCP stderr"))?;
        let drain = tokio::spawn(async move {
            let mut buf = [0; 8192];
            while let Ok(1..) = stderr.read(&mut buf).await {}
        });
        Ok(Self {
            #[cfg(unix)]
            group,
            child,
            stdin,
            stdout: BufReader::new(stdout),
            drain,
        })
    }

    pub async fn dead(&mut self) -> bool {
        #[cfg(unix)]
        let exited = self.group.0.is_some_and(|pid| exited(pid.as_raw()));
        #[cfg(not(unix))]
        let exited = self.child.try_wait().ok().flatten().is_some();

        exited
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
        let stdin = self.stdin.as_mut().ok_or(Fault("MCP stdin is closed"))?;
        let mut rest = buf.as_slice();
        while !rest.is_empty() {
            let n = stdin.write(rest).await.unwrap_or(0);
            if n == 0 {
                return Err(Fault("MCP subprocess disconnected while writing"));
            }
            rest = &rest[n..];
        }
        *sent = true;
        Ok(())
    }

    async fn frame(&mut self, buf: &mut Vec<u8>) -> Result<(), Fault> {
        loop {
            let chunk = self
                .stdout
                .fill_buf()
                .await
                .map_err(|_| Fault("MCP stdout read failed"))?;
            if chunk.is_empty() {
                return Err(Fault("MCP subprocess disconnected before replying"));
            }
            let end = memchr::memchr(b'\n', chunk);
            let n = end.map_or(chunk.len(), |i| i + 1);
            if n > FRAME_LIMIT - buf.len() {
                return Err(Fault("MCP stdio frame exceeds the byte limit"));
            }
            buf.extend_from_slice(&chunk[..n]);
            self.stdout.consume(n);
            if end.is_some() {
                return Ok(());
            }
        }
    }

    pub async fn close(mut self) -> Result<(), Fault> {
        self.stdin.take();
        #[cfg(unix)]
        let kill = self.group.kill();
        #[cfg(not(unix))]
        let kill = self
            .child
            .start_kill()
            .map_err(|_| Fault("could not kill MCP subprocess"));
        if kill.is_err() {
            let _ = self.child.start_kill();
        }
        let waited = timeout(Duration::from_secs(5), self.child.wait()).await;
        self.drain.abort();
        let _ = (&mut self.drain).await;
        if !matches!(waited, Ok(Ok(_))) {
            return Err(Fault("could not reap MCP subprocess"));
        }
        kill
    }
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

#[cfg(unix)]
struct Group(Option<nix::unistd::Pid>);

#[cfg(unix)]
impl Group {
    fn kill(&mut self) -> Result<(), Fault> {
        use nix::{
            errno::Errno,
            sys::signal::{Signal, killpg},
        };
        if let Some(pid) = self.0 {
            match killpg(pid, Signal::SIGKILL) {
                Ok(()) | Err(Errno::ESRCH) => {}
                Err(Errno::EPERM) if only_exited_leader(pid.as_raw()) => {}
                Err(_) => return Err(Fault("could not kill MCP process group")),
            }
            self.0 = None;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

// Keep the leader waitable until its process group has been signalled.
#[cfg(unix)]
#[allow(unsafe_code)]
fn exited(pid: i32) -> bool {
    use nix::libc::{P_PID, WEXITED, WNOHANG, WNOWAIT, id_t, siginfo_t, waitid};
    let mut info = std::mem::MaybeUninit::<siginfo_t>::zeroed();
    unsafe {
        waitid(
            P_PID,
            pid as id_t,
            info.as_mut_ptr(),
            WEXITED | WNOHANG | WNOWAIT,
        ) == 0
            && info.assume_init().si_pid() != 0
    }
}

// Darwin can report EPERM for a process group whose sole member is a zombie.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn only_exited_leader(pid: i32) -> bool {
    let mut pids = [0_i32; 2];
    let n = unsafe {
        nix::libc::proc_listpgrppids(pid, pids.as_mut_ptr().cast(), size_of_val(&pids) as i32)
    };
    n == 1 && pids[0] == pid && exited(pid)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn only_exited_leader(_: i32) -> bool {
    false
}
