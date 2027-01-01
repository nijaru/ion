//! The CLI re-execs itself as the shell's parent. Only that parent can
//! signal the group while the leader PID is pinned, then reap and confirm
//! cleanup. Losing the CLI closes a private socket, just like cancellation.

use ion_agent::{HostPermissions, Policy, ToolError, process::Process};
use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{net::UnixStream, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{ExitCode, ExitStatus, Stdio},
    sync::OnceLock,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
};

const MODE: &str = "--ion-shell-supervisor-v1";
static EXE: OnceLock<io::Result<PathBuf>> = OnceLock::new();

/// Call at executable startup before creating a runtime. Return any supplied
/// exit code directly. Other embedding hosts retain in-process supervision.
pub fn init_shell_supervisor() -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(MODE.as_ref()) {
        EXE.get_or_init(std::env::current_exe);
        return None;
    }
    Some(match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    })
}

// Only a confirmed settlement carries a raw wait status. A missing or
// malformed receipt must never look like a failed command safe to repeat.
#[derive(serde::Serialize, serde::Deserialize)]
enum Receipt {
    Exited(i32),
    Denied(String),
    NotStarted(String),
    Unconfirmed(String),
}

fn run(mut args: impl Iterator<Item = std::ffi::OsString>) -> io::Result<()> {
    let invalid = || io::Error::other("invalid shell supervisor invocation");
    let fd = args
        .next()
        .and_then(|n| n.to_str()?.parse::<i32>().ok())
        .filter(|n| *n > 2)
        .ok_or_else(invalid)?;
    let mut socket = control(fd)?;
    let permissions = match args.next().as_deref().and_then(|s| s.to_str()) {
        Some("full") => HostPermissions::Unsandboxed,
        Some("seatbelt") => HostPermissions::Seatbelt,
        Some("landlock") => HostPermissions::LandlockSeccomp,
        _ => return Err(invalid()),
    };
    let command = args.next().ok_or_else(invalid)?;
    let workspace = args.next().map(PathBuf::from);
    let policy = Policy {
        permissions,
        worktree: false,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let receipt = runtime.block_on(supervise(
        &socket,
        command.to_str().ok_or_else(invalid)?,
        &policy,
        workspace.as_deref(),
    ))?;
    // The peer waits for exit before reading. Never block on a full socket
    // or write supervisor diagnostics into a potentially full tool pipe.
    if matches!(receipt, Receipt::Denied(_) | Receipt::NotStarted(_)) {
        socket.write_all(b"-")?;
    }
    socket.write_all(&serde_json::to_vec(&receipt)?)
}

#[allow(unsafe_code)]
fn control(fd: i32) -> io::Result<UnixStream> {
    // SAFETY: argv is not proof of ownership. Duplicate before wrapping
    // and keep both descriptors out of the target's exec.
    unsafe {
        if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        let copy = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(UnixStream::from_raw_fd(copy))
    }
}

async fn supervise(
    mut socket: &UnixStream,
    command: &str,
    policy: &Policy,
    workspace: Option<&Path>,
) -> io::Result<Receipt> {
    socket.set_nonblocking(true)?;
    let mut owner = tokio::net::UnixStream::from_std(socket.try_clone()?)?;
    let mut byte = [0];
    if !matches!(socket.read(&mut byte), Err(e) if e.kind() == io::ErrorKind::WouldBlock) {
        return Ok(Receipt::NotStarted(
            "owner closed before shell launch".into(),
        ));
    }
    let null = std::fs::File::open("/dev/null")?;
    let mut child = match ion_agent::process::launch(|scope| {
        super::process::launch(
            scope,
            command,
            &std::env::current_dir()?,
            policy,
            workspace,
            |cmd| {
                cmd.stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit());
            },
        )
    })
    .await
    {
        Ok(child) => child,
        Err(ToolError::Denied(msg)) => return Ok(Receipt::Denied(msg)),
        Err(e) => return Ok(Receipt::NotStarted(e.to_string())),
    };
    // Never acknowledge managed input on behalf of a shell that has
    // closed stdin. Signal readiness only after the real exec succeeded.
    let ready = rustix::stdio::dup2_stdin(null)
        .map_err(io::Error::from)
        .and_then(|()| socket.write_all(b"+"));
    let observed = match ready {
        Err(err) => Err(err),
        Ok(()) => tokio::select! {
            _ = owner.read(&mut byte) => Ok(()),
            result = child.wait_exit() => result,
        },
    };
    let result = super::process::settled(child.finish().await);
    Ok(match (result, observed) {
        (Ok(status), Ok(())) => Receipt::Exited(status.into_raw()),
        (Err(err), _) => Receipt::Unconfirmed(err.to_string()),
        (_, Err(err)) => Receipt::Unconfirmed(err.to_string()),
    })
}

pub(super) enum Shell {
    Local(Process),
    Supervised {
        child: Child,
        socket: tokio::net::UnixStream,
    },
}

impl Shell {
    pub(super) fn spawn(
        scope: &mut ion_agent::process::Launch,
        command: &str,
        cwd: &Path,
        policy: &Policy,
        workspace: Option<&Path>,
        configure: impl Fn(&mut Command),
    ) -> Result<Self, ToolError> {
        let Some(exe) = EXE.get() else {
            return Ok(Self::Local(super::process::launch(
                scope, command, cwd, policy, workspace, configure,
            )?));
        };
        let (socket, peer) = UnixStream::pair()?;
        socket.set_nonblocking(true)?;
        let socket = tokio::net::UnixStream::from_std(socket)?;
        let mut cmd = Command::new(
            exe.as_ref()
                .map_err(|err| ToolError::Failed(err.to_string()))?,
        );
        cmd.arg(MODE)
            .arg(peer.as_raw_fd().to_string())
            .arg(match policy.permissions {
                HostPermissions::Unsandboxed => "full",
                HostPermissions::Seatbelt => "seatbelt",
                HostPermissions::LandlockSeccomp => "landlock",
            })
            .arg(command)
            .args(workspace);
        configure(&mut cmd);
        // The supervisor must survive signals sent to the terminal group.
        cmd.process_group(0);
        #[allow(unsafe_code)]
        // SAFETY: the hook owns the descriptor; fcntl is async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(peer.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        drop(cmd); // releases our copy of the supervisor's endpoint
        Ok(Self::Supervised { child, socket })
    }

    pub(super) async fn ready(mut self) -> Result<Self, ToolError> {
        if let Self::Supervised { socket, .. } = &mut self
            && !matches!(socket.read_u8().await, Ok(b'+'))
        {
            self.finish().await?;
            return Err(ToolError::Cleanup("missing shell launch receipt".into()));
        }
        Ok(self)
    }

    pub(super) fn pipes(
        &mut self,
    ) -> (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>) {
        match self {
            Self::Local(p) => (p.stdin.take(), p.stdout.take(), p.stderr.take()),
            Self::Supervised { child, .. } => {
                (child.stdin.take(), child.stdout.take(), child.stderr.take())
            }
        }
    }

    pub(super) fn exited(&mut self) -> io::Result<bool> {
        match self {
            Self::Local(p) => p.exited(),
            Self::Supervised { child, .. } => child.try_wait().map(|s| s.is_some()),
        }
    }

    pub(super) async fn finish(&mut self) -> Result<ExitStatus, ToolError> {
        let unknown =
            |err: io::Error| ToolError::Cleanup(format!("command may still be running; {err}"));
        let (child, socket) = match self {
            Self::Local(p) => {
                return super::process::settled(p.finish().await);
            }
            Self::Supervised { child, socket } => (child, socket),
        };
        let _ = socket.shutdown().await;
        let status = child.wait().await.map_err(unknown)?;
        if !status.success() {
            return Err(unknown(io::Error::other(format!(
                "shell supervisor exited with {status}"
            ))));
        }
        let mut bytes = Vec::new();
        socket
            .take(65536)
            .read_to_end(&mut bytes)
            .await
            .map_err(unknown)?;
        match serde_json::from_slice(&bytes).map_err(|e| unknown(e.into()))? {
            Receipt::Exited(raw) => Ok(ExitStatus::from_raw(raw)),
            Receipt::Denied(msg) => Err(ToolError::Denied(msg)),
            Receipt::NotStarted(msg) => Err(ToolError::Failed(msg)),
            Receipt::Unconfirmed(msg) => Err(unknown(io::Error::other(msg))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn successful_supervisor_exit_without_a_complete_receipt_is_unknown() {
        for bytes in [b"".as_slice(), br#"{"Exited":0"#] {
            let (socket, mut peer) = tokio::net::UnixStream::pair().unwrap();
            peer.write_all(bytes).await.unwrap();
            drop(peer);
            let child = Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .spawn()
                .unwrap();
            let mut shell = Shell::Supervised { child, socket };
            assert!(matches!(shell.finish().await, Err(ToolError::Cleanup(_))));
        }
    }
}
