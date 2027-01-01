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
    process::ChildStdout,
    task::JoinHandle,
    time::timeout,
};

use ion_agent::{Policy, process::Process};

use super::{
    client::{FRAME_LIMIT, Fault, Reply, decode, encode},
    config,
};
use crate::ChildEnv;

pub(super) struct Stdio {
    child: Process,
    stdout: BufReader<ChildStdout>,
    drain: JoinHandle<()>,
}

impl Stdio {
    pub async fn new(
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
        let mut child = Process::spawn(&mut cmd)
            .await
            .map_err(|_| Fault::Message("could not start MCP subprocess"))?;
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
            child,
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
        for response in frame.responses {
            self.send(encode(&response)?, &mut false).await?;
        }
        Ok(frame.reply)
    }

    pub async fn send(&mut self, mut buf: Vec<u8>, sent: &mut bool) -> Result<(), Fault> {
        buf.push(b'\n');
        let stdin = self
            .child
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

    fn exited(&mut self) -> bool {
        self.child.exited().unwrap_or(false)
    }

    pub async fn finish(&mut self) {
        self.child.stdin.take();
        // Only normal shutdown offers EOF grace. A server flushing its last
        // notifications must not block on a full pipe or delay forced cleanup.
        if timeout(Duration::from_millis(500), self.drain_until_exit())
            .await
            .is_ok()
        {
            return;
        }
        if self.child.terminate() {
            let _ = timeout(Duration::from_secs(2), self.drain_until_exit()).await;
        }
    }

    async fn drain_until_exit(&mut self) {
        let _ = tokio::io::copy(&mut self.stdout, &mut tokio::io::sink()).await;
        let _ = self.child.wait_exit().await;
    }

    pub async fn close(mut self) -> Result<(), Fault> {
        let result = timeout(Duration::from_secs(5), self.child.finish()).await;
        self.drain.abort();
        let _ = (&mut self.drain).await;
        let result = result.map_err(|_| Fault::Message("MCP subprocess cleanup timed out"))?;
        match (result.status, result.cleanup) {
            (Ok(_), Ok(())) => Ok(()),
            (Ok(_), Err(err)) => Err(Fault::Transport(format!("MCP {err}"))),
            (Err(err), cleanup) => {
                let detail = cleanup.err().map_or(String::new(), |e| format!("; {e}"));
                Err(Fault::Transport(format!(
                    "could not reap MCP subprocess: {err}{detail}"
                )))
            }
        }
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
        .chain(
            cfg.env
                .iter()
                .filter(|(key, _)| !crate::config::search_key(&key.to_ascii_uppercase()))
                .map(|(key, val)| (key.clone(), val.into())),
        )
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

    #[test]
    fn explicit_environment_cannot_restore_search_keys() {
        let cfg = serde_json::from_value(serde_json::json!({
            "command":"unused",
            "env_allow":["PARALLEL_API_KEY", "X_WORK_API_BEARER_TOKEN"],
            "env":{"EXA_TEAM_API_KEY":"fixture", "brave_api_key":"fixture", "LANG":"C"}
        }))
        .unwrap();
        assert_eq!(
            environment(&cfg, &ChildEnv::default()),
            [("LANG".into(), "C".into())]
        );
    }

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
        let mut server = Stdio::new(&cfg, &[], &Policy::default()).await.unwrap();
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
}
