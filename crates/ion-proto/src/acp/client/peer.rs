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
#[cfg(unix)]
const EXIT_POLL: Duration = Duration::from_millis(10);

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
    #[cfg(unix)]
    let watch = group.id.map(watch::Watch::new);
    let (Some(stdout), Some(stdin), Some(stderr)) =
        (child.stdout.take(), child.stdin.take(), child.stderr.take())
    else {
        return Err(io::Error::other("ACP child pipes were not available").into());
    };
    let stderr = tokio::spawn(drain(stderr, secrets.clone()));
    Ok((
        stdout,
        stdin,
        Peer {
            group,
            child,
            #[cfg(unix)]
            watch,
            stderr,
            exited: false,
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
    // Declared before `child` so an abrupt drop kills the group while the leader PID is reserved.
    group: Group,
    child: Child,
    #[cfg(unix)]
    watch: Option<watch::Watch>,
    stderr: JoinHandle<Tail>,
    exited: bool,
    status: Option<io::Result<ExitStatus>>,
    pub(super) secrets: Secrets,
}

impl Peer {
    /// Waits for leader exit without reaping on Unix so `killpg` cannot target a recycled PGID.
    pub(super) async fn wait_exit(&mut self) {
        if self.exited {
            return;
        }
        #[cfg(unix)]
        if let Some(watch) = &mut self.watch {
            loop {
                match watch.poll(&mut self.child) {
                    Ok(watch::Exit::Running) => sleep(EXIT_POLL).await,
                    Ok(watch::Exit::Waitable) => {
                        self.exited = true;
                        return;
                    }
                    Ok(watch::Exit::Reaped) => {
                        self.group.disarm();
                        self.status = Some(self.child.wait().await);
                        self.exited = true;
                        return;
                    }
                    Err(_) => {
                        // Preserve process-group custody: leave cleanup to `finish()` instead of
                        // disarming the group or reaping the leader PID early.
                        std::future::pending::<()>().await;
                    }
                }
            }
        }
        self.status = Some(self.child.wait().await);
        self.exited = true;
    }

    pub(super) async fn finish(mut self) -> Report {
        if !self.exited {
            let _ = timeout(GRACE, self.wait_exit()).await;
        }
        let mut err = None;
        match self.group.signal(false, self.exited) {
            Ok(true) => {
                // The leader may have exited while its descendants still hold the group open.
                let ((), ()) = tokio::join!(sleep(GRACE), async {
                    let _ = timeout(GRACE, self.wait_exit()).await;
                });
                if let Err(e) = self.group.signal(true, self.exited) {
                    err = Some(e);
                }
                self.group.disarm();
            }
            Ok(false) => self.group.disarm(),
            Err(e) => {
                err = Some(e);
                self.group.disarm();
            }
        }
        if self.status.is_none() {
            if !self.exited
                && let Err(e) = self.child.start_kill()
            {
                err.get_or_insert(e);
            }
            self.status = Some(self.child.wait().await);
            self.exited = true;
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
            // Drop any partial UTF-8 sequence or line fragment after ring eviction.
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

impl Tail {
    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let n = data.len();
        if n >= STDERR_LIMIT {
            self.truncated = true;
            self.bytes.clear();
            self.bytes.extend(&data[n - STDERR_LIMIT..]);
        } else {
            let discard = (self.bytes.len() + n).saturating_sub(STDERR_LIMIT);
            self.truncated |= discard != 0;
            self.bytes.drain(..discard);
            self.bytes.extend(data);
        }
    }
}

async fn drain(mut stderr: tokio::process::ChildStderr, secrets: Secrets) -> Tail {
    let mut tail = Tail::default();
    let mut pending = Vec::new();
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = stderr.read(&mut buf).await {
        pending.extend_from_slice(&buf[..n]);
        redact_into(&mut pending, &secrets, false, &mut tail);
    }
    redact_into(&mut pending, &secrets, true, &mut tail);
    tail
}

fn redact_into(pending: &mut Vec<u8>, secrets: &Secrets, eof: bool, tail: &mut Tail) {
    let max_len = secrets.max_len();
    if max_len == 0 {
        tail.push(pending);
        pending.clear();
        return;
    }
    let mut pos = 0;
    while pos < pending.len() && (eof || pending.len() - pos >= max_len) {
        if let Some(secret) = secrets.match_bytes(&pending[pos..]) {
            tail.push(b"[redacted]");
            pos += secret;
            continue;
        }
        let end = if eof {
            pending.len()
        } else {
            pending.len() + 1 - max_len
        };
        let next = pending[pos + 1..end]
            .iter()
            .position(|&b| secrets.starts_byte(b))
            .map_or(end, |off| pos + 1 + off);
        tail.push(&pending[pos..next]);
        pos = next;
    }
    pending.drain(..pos);
}

#[derive(Clone)]
pub(super) struct Secrets {
    values: Arc<Vec<String>>,
    first: Arc<[bool; 256]>,
}

impl Default for Secrets {
    fn default() -> Self {
        Self {
            values: Arc::new(Vec::new()),
            first: Arc::new([false; 256]),
        }
    }
}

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
        let mut first = [false; 256];
        for v in &values {
            first[v.as_bytes()[0] as usize] = true;
        }
        Self {
            values: Arc::new(values),
            first: Arc::new(first),
        }
    }

    fn max_len(&self) -> usize {
        self.values.first().map_or(0, String::len)
    }

    fn starts_byte(&self, b: u8) -> bool {
        self.first[b as usize]
    }

    fn match_bytes(&self, bytes: &[u8]) -> Option<usize> {
        if !self.first[*bytes.first()? as usize] {
            return None;
        }
        self.values
            .iter()
            .find(|s| bytes.starts_with(s.as_bytes()))
            .map(String::len)
    }

    pub(super) fn diagnostic(&self, mut text: &str, cap: usize) -> String {
        let mut out = String::new();
        while let Some(ch) = text.chars().next() {
            if let Some(len) = self.match_bytes(text.as_bytes()) {
                const MARK: &str = "[redacted]";
                if out.len() + MARK.len() > cap {
                    break;
                }
                out.push_str(MARK);
                text = &text[len..];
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

    fn signal(&self, _kill: bool, _exited: bool) -> io::Result<bool> {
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
                // Darwin reports EPERM when a process group contains only its zombie leader.
                Err(Errno::EPERM) if cfg!(target_vendor = "apple") && _exited => Ok(false),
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
        let _ = self.signal(true, false);
    }
}

#[cfg(unix)]
mod watch {
    use nix::{errno::Errno, unistd::Pid};
    use tokio::process::Child;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum Exit {
        Running,
        Waitable,
        #[allow(dead_code)]
        Reaped,
    }

    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "haiku",
        all(target_os = "linux", not(target_env = "uclibc")),
    ))]
    pub(super) struct Watch(Pid);

    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "haiku",
        all(target_os = "linux", not(target_env = "uclibc")),
    ))]
    impl Watch {
        pub(super) fn new(pid: Pid) -> Self {
            Self(pid)
        }

        pub(super) fn poll(&mut self, _: &mut Child) -> Result<Exit, Errno> {
            use nix::sys::wait::{Id, WaitPidFlag as F, WaitStatus, waitid};

            match waitid(Id::Pid(self.0), F::WEXITED | F::WNOHANG | F::WNOWAIT) {
                Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => Ok(Exit::Running),
                Ok(_) => Ok(Exit::Waitable),
                Err(err) => Err(err),
            }
        }
    }

    #[cfg(any(
        target_vendor = "apple",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd",
    ))]
    pub(super) use kqueue::Watch;

    #[cfg(any(
        target_vendor = "apple",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd",
    ))]
    mod kqueue {
        use super::*;
        use nix::{
            fcntl::{FcntlArg, FdFlag, fcntl},
            sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue},
        };

        pub(crate) struct Watch {
            queue: Result<Kqueue, Errno>,
            exited: bool,
        }

        impl Watch {
            pub(crate) fn new(pid: Pid) -> Self {
                let queue = Kqueue::new().and_then(|queue| {
                    fcntl(&queue, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
                    let event = KEvent::new(
                        pid.as_raw() as _,
                        EventFilter::EVFILT_PROC,
                        EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
                        FilterFlag::NOTE_EXIT,
                        0,
                        0,
                    );
                    queue.kevent(&[event], &mut [], Some(zero()))?;
                    Ok(queue)
                });
                Self {
                    exited: matches!(queue, Err(Errno::ESRCH)),
                    queue,
                }
            }

            pub(crate) fn poll(&mut self, _: &mut Child) -> Result<Exit, Errno> {
                if !self.exited {
                    let queue = self.queue.as_ref().map_err(|err| *err)?;
                    let mut events = [KEvent::new(
                        0,
                        EventFilter::EVFILT_PROC,
                        EvFlags::empty(),
                        FilterFlag::empty(),
                        0,
                        0,
                    )];
                    match queue.kevent(&[], &mut events, Some(zero())) {
                        Ok(n) => self.exited = n != 0,
                        Err(Errno::EINTR) => {}
                        Err(err) => return Err(err),
                    }
                }
                Ok(if self.exited {
                    Exit::Waitable
                } else {
                    Exit::Running
                })
            }
        }

        fn zero() -> nix::libc::timespec {
            nix::libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            }
        }
    }

    #[cfg(not(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "haiku",
        all(target_os = "linux", not(target_env = "uclibc")),
        target_vendor = "apple",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd",
    )))]
    pub(super) struct Watch;

    #[cfg(not(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "haiku",
        all(target_os = "linux", not(target_env = "uclibc")),
        target_vendor = "apple",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd",
    )))]
    impl Watch {
        pub(super) fn new(_: Pid) -> Self {
            Self
        }

        pub(super) fn poll(&mut self, child: &mut Child) -> Result<Exit, Errno> {
            match child.try_wait() {
                Ok(Some(_)) => Ok(Exit::Reaped),
                Ok(None) => Ok(Exit::Running),
                Err(err) => Err(Errno::from_raw(
                    err.raw_os_error().unwrap_or(nix::libc::EIO),
                )),
            }
        }
    }
}
