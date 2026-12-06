use std::{
    collections::VecDeque,
    io,
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};

use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
    time::{sleep, timeout},
};

use super::{ClientConfig, TransportConfig};
use crate::ProtoError;

pub(super) const GRACE: Duration = Duration::from_millis(250);
const STDERR_LIMIT: usize = 16 * 1024;

pub(super) fn spawn(
    cfg: ClientConfig,
) -> Result<(ChildStdout, ChildStdin, Peer, TransportConfig), ProtoError> {
    let secrets = Secrets::new(&cfg.env);
    let mut cmd = Command::new(cfg.program);
    cmd.args(cfg.args)
        .envs(cfg.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cfg.cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let group = Group::new(&child);
    let (Some(stdout), Some(stdin), Some(stderr)) =
        (child.stdout.take(), child.stdin.take(), child.stderr.take())
    else {
        return Err(io::Error::other("ACP child pipes were not available").into());
    };
    let stderr = tokio::spawn(drain(stderr));
    Ok((
        stdout,
        stdin,
        Peer {
            child,
            group,
            stderr,
            status: None,
            secrets,
        },
        TransportConfig {
            client_name: cfg.client_name,
            client_version: cfg.client_version,
            request_timeout: cfg.request_timeout,
            cancel_timeout: cfg.cancel_timeout,
            permission_policy: cfg.permission_policy,
        },
    ))
}

pub(super) struct Peer {
    child: Child,
    group: Group,
    stderr: JoinHandle<Tail>,
    status: Option<io::Result<ExitStatus>>,
    pub(super) secrets: Secrets,
}

impl Peer {
    pub(super) async fn wait(&mut self) {
        if self.status.is_none() {
            self.status = Some(self.child.wait().await);
        }
    }

    pub(super) async fn finish(mut self) -> Report {
        let _ = timeout(GRACE, self.wait()).await;
        let mut err = None;
        match self.group.signal(false) {
            Ok(true) => {
                // The leader may have exited while its descendants still hold the group open.
                let ((), ()) = tokio::join!(sleep(GRACE), async {
                    let _ = timeout(GRACE, self.wait()).await;
                });
                if let Err(e) = self.group.signal(true) {
                    err = Some(e);
                } else {
                    self.group.disarm();
                }
            }
            Ok(false) => self.group.disarm(),
            Err(e) => err = Some(e),
        }
        if self.status.is_none() {
            if let Err(e) = self.child.start_kill() {
                err.get_or_insert(e);
            }
            self.wait().await;
        }
        let status = match self.status.take() {
            Some(Ok(status)) => Some(status),
            Some(Err(e)) => {
                err.get_or_insert(e);
                None
            }
            None => None,
        };
        let stderr = match timeout(GRACE, &mut self.stderr).await {
            Ok(Ok(tail)) => tail,
            Ok(Err(e)) => {
                err.get_or_insert(io::Error::other(e));
                Tail::default()
            }
            Err(_) => {
                self.stderr.abort();
                let _ = (&mut self.stderr).await;
                Tail::default()
            }
        };
        Report {
            status,
            err,
            stderr,
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.stderr.abort();
    }
}

pub(super) struct Report {
    status: Option<ExitStatus>,
    err: Option<io::Error>,
    stderr: Tail,
}

impl Report {
    pub(super) fn describe(&self, reason: &str, secrets: &Secrets) -> String {
        let mut msg = if let Some(status) = self.status {
            format!("{reason} ({status})")
        } else {
            format!("{reason} (exit status unavailable)")
        };
        if let Some(err) = &self.err {
            msg.push_str(&format!("; cleanup: {err}"));
        }
        let bytes: Vec<_> = self.stderr.bytes.iter().copied().collect();
        let mut bytes = bytes.as_slice();
        if self.stderr.truncated {
            // The oldest retained bytes may start in the middle of a credential or UTF-8 codepoint.
            bytes = bytes
                .iter()
                .position(|b| *b == b'\n')
                .map_or(&[], |i| &bytes[i + 1..]);
        }
        let stderr = secrets.diagnostic(&String::from_utf8_lossy(bytes), STDERR_LIMIT);
        let stderr = stderr.trim();
        if !stderr.is_empty() {
            msg.push_str("; stderr: ");
            msg.push_str(stderr);
        }
        msg
    }

    pub(super) fn cleanup_result(self) -> Result<(), ProtoError> {
        self.err.map_or(Ok(()), |err| Err(err.into()))
    }
}

#[derive(Default)]
struct Tail {
    bytes: VecDeque<u8>,
    truncated: bool,
}

async fn drain(mut stderr: tokio::process::ChildStderr) -> Tail {
    let mut tail = Tail::default();
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = stderr.read(&mut buf).await {
        let discard = (tail.bytes.len() + n).saturating_sub(STDERR_LIMIT);
        tail.truncated |= discard != 0;
        tail.bytes.drain(..discard);
        tail.bytes.extend(&buf[..n]);
    }
    tail
}

#[derive(Clone, Default)]
pub(super) struct Secrets(Arc<Vec<String>>);

impl Secrets {
    fn new(env: &[(String, String)]) -> Self {
        let mut values: Vec<String> = env.iter().map(|(_, val)| val.clone()).collect();
        values.extend(std::env::vars_os().filter_map(|(key, val)| {
            let key = key.to_str()?.to_ascii_uppercase();
            [
                "TOKEN",
                "SECRET",
                "PASSWORD",
                "PASSWD",
                "API_KEY",
                "CREDENTIAL",
            ]
            .iter()
            .any(|s| key.contains(s))
            .then(|| val.into_string().ok())
            .flatten()
        }));
        values.retain(|v| !v.is_empty());
        values.sort_unstable_by_key(|v| std::cmp::Reverse(v.len()));
        values.dedup();
        Self(Arc::new(values))
    }

    pub(super) fn diagnostic(&self, mut text: &str, cap: usize) -> String {
        let mut out = String::new();
        while let Some(ch) = text.chars().next() {
            if let Some(secret) = self.0.iter().find(|s| text.starts_with(s.as_str())) {
                const MARK: &str = "[redacted]";
                if out.len() + MARK.len() > cap {
                    break;
                }
                out.push_str(MARK);
                text = &text[secret.len()..];
                continue;
            }
            if out.len() + ch.len_utf8() > cap {
                break;
            }
            text = &text[ch.len_utf8()..];
            if !ch.is_control() || matches!(ch, '\n' | '\t') {
                out.push(ch);
            }
        }
        out
    }
}

struct Group {
    #[cfg(unix)]
    id: Option<nix::unistd::Pid>,
}

impl Group {
    fn new(_child: &Child) -> Self {
        Self {
            #[cfg(unix)]
            id: _child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .map(nix::unistd::Pid::from_raw),
        }
    }

    fn signal(&self, _kill: bool) -> io::Result<bool> {
        #[cfg(unix)]
        if let Some(id) = self.id {
            use nix::{
                errno::Errno,
                sys::signal::{Signal, killpg},
            };
            let sig = if _kill {
                Signal::SIGKILL
            } else {
                Signal::SIGTERM
            };
            return match killpg(id, sig) {
                Ok(()) => Ok(true),
                Err(Errno::ESRCH) => Ok(false),
                Err(err) => Err(io::Error::from_raw_os_error(err as i32)),
            };
        }
        Ok(false)
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.id = None;
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.signal(true);
    }
}
