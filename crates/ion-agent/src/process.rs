//! Native subprocess custody shared by shell tools and protocol peers.

use std::{io, process::ExitStatus, time::Duration};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

#[cfg(unix)]
use rustix::{
    io::Errno,
    process::{Pid, Signal, getpgid, kill_process_group, test_kill_process_group},
};

/// Owns the only handle that can reap the leader. Pipes can move to independent
/// tasks, but neither the child nor the right to signal its group can escape.
pub struct Process {
    child: Child,
    #[cfg(unix)]
    group: Option<Pid>,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

/// A valid leader status does not prove that descendants have stopped.
pub struct Settlement {
    pub status: io::Result<ExitStatus>,
    pub cleanup: io::Result<()>,
}

impl Process {
    /// On Unix the command must start its own group (`process_group(0)` or `setsid`).
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        // On Unix only this owner may signal, including on a failed wait.
        let mut child = cmd.kill_on_drop(!cfg!(unix)).spawn()?;
        #[cfg(unix)]
        let pid = child
            .id()
            .and_then(group_id)
            .filter(|&pid| {
                // A fast exit can make the leader invisible to getpgid on Darwin.
                match getpgid(Some(pid)) {
                    Ok(group) => group == pid,
                    Err(err) => err == Errno::SRCH,
                }
            })
            .ok_or_else(|| {
                let _ = child.start_kill();
                io::Error::other("invalid process group leader")
            })?;
        Ok(Self {
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
            #[cfg(unix)]
            group: Some(pid),
        })
    }

    /// Observe exit without freeing the PID before the last group signal.
    #[cfg(all(
        unix,
        not(any(
            target_os = "openbsd",
            target_os = "redox",
            target_os = "cygwin",
            target_os = "horizon"
        ))
    ))]
    pub fn exited(&mut self) -> io::Result<bool> {
        use rustix::process::{WaitId, WaitIdOptions as W, waitid};
        let Some(pid) = self.group else {
            return Ok(true);
        };
        match waitid(WaitId::Pid(pid), W::EXITED | W::NOHANG | W::NOWAIT) {
            Ok(status) => Ok(status.is_some()),
            Err(Errno::INTR) => Ok(false),
            Err(err) => {
                if err == Errno::CHILD {
                    self.group = None;
                }
                Err(err.into())
            }
        }
    }

    #[cfg(any(
        not(unix),
        target_os = "openbsd",
        target_os = "redox",
        target_os = "cygwin",
        target_os = "horizon"
    ))]
    pub fn exited(&mut self) -> io::Result<bool> {
        let status = self.child.try_wait();
        // Without NOWAIT even observation can release the PID. Fail closed.
        #[cfg(unix)]
        if !matches!(status, Ok(None)) {
            self.group = None;
        }
        status.map(|s| s.is_some())
    }

    pub async fn wait_exit(&mut self) -> io::Result<()> {
        while !self.exited()? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    /// Offer graceful shutdown. Only delivery warrants a grace period; the
    /// final kill and disappearance check are still required either way.
    pub fn terminate(&self) -> bool {
        #[cfg(unix)]
        return self
            .group
            .is_some_and(|pid| kill_process_group(pid, Signal::TERM).is_ok());
        #[cfg(not(unix))]
        false
    }

    #[cfg(unix)]
    fn kill(&mut self, pid: Pid) -> rustix::io::Result<()> {
        let signal = kill_process_group(pid, Signal::KILL);
        if signal.is_err() {
            let _ = self.child.start_kill();
        }
        signal
    }

    #[cfg(unix)]
    pub async fn finish(&mut self) -> Settlement {
        self.stdin.take();
        // Disarm synchronously before the first potentially reaping await.
        // Cancellation during wait or a later probe must never re-arm Drop.
        let Some(pid) = self.group.take() else {
            return Settlement {
                status: self.child.wait().await,
                cleanup: Err(io::Error::other(
                    "process group cleanup unconfirmed after early reap",
                )),
            };
        };
        let signal = self.kill(pid);
        let status = self.child.wait().await;
        let cleanup = if status.is_ok() {
            confirm(pid, signal).await
        } else {
            signal
        };
        Settlement {
            status,
            cleanup: cleanup.map_err(|err| {
                io::Error::other(format!("process group {pid} cleanup unconfirmed: {err}"))
            }),
        }
    }

    #[cfg(not(unix))]
    pub async fn finish(&mut self) -> Settlement {
        self.stdin.take();
        let cleanup = self.child.start_kill();
        Settlement {
            status: self.child.wait().await,
            cleanup,
        }
    }
}

#[cfg(unix)]
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(pid) = self.group.take() {
            let _ = self.kill(pid);
        }
    }
}

#[cfg(unix)]
fn group_id(id: u32) -> Option<Pid> {
    // kill(-1, ...) is a broadcast, and 0 addresses our own group.
    i32::try_from(id)
        .ok()
        .filter(|id| *id > 1)
        .and_then(Pid::from_raw)
}

#[cfg(unix)]
async fn confirm(pid: Pid, signal: rustix::io::Result<()>) -> rustix::io::Result<()> {
    // Success may cover only one member. Darwin may report PERM for a lone
    // zombie leader. After reap only signal-zero probes are safe in either case.
    match signal {
        Err(Errno::SRCH) => return Ok(()),
        Ok(()) | Err(Errno::PERM) => {}
        Err(err) => return Err(err),
    }
    let mut remaining = Errno::BUSY;
    for delay in [0, 1, 2, 4, 8, 16, 32, 64, 128, 256, 512] {
        if delay != 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        remaining = match test_kill_process_group(pid) {
            Err(Errno::SRCH) => return Ok(()),
            Err(err) => err,
            Ok(()) => Errno::BUSY,
        };
    }
    Err(signal.err().unwrap_or(remaining))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn reject_broadcast_and_invalid_ids() {
        for id in [0, 1, u32::MAX] {
            assert!(group_id(id).is_none());
        }
    }

    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    #[tokio::test]
    async fn observation_reserves_leader_until_final_signal() {
        let mut process = Process::spawn(
            Command::new("/bin/sh")
                .args(["-c", "exit 23"])
                .process_group(0),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), process.wait_exit())
            .await
            .unwrap()
            .unwrap();
        assert!(process.exited().unwrap());
        assert!(process.group.is_some());
        let result = process.finish().await;
        assert_eq!(result.status.unwrap().code(), Some(23));
        result.cleanup.unwrap();
        assert!(process.group.is_none());
        assert!(!process.terminate());
    }

    #[tokio::test]
    async fn early_reap_disarms_signals_and_is_not_confirmation() {
        let mut process = Process::spawn(
            Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .process_group(0),
        )
        .unwrap();
        process.child.wait().await.unwrap();
        let _ = process.exited();
        assert!(process.group.is_none());
        assert!(!process.terminate());
        let result = process.finish().await;
        assert!(result.status.unwrap().success());
        assert!(
            result
                .cleanup
                .unwrap_err()
                .to_string()
                .contains("unconfirmed")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn surviving_group_is_unconfirmed_even_if_the_signal_succeeded() {
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = group_id(child.id().unwrap()).unwrap();
        for signal in [Err(Errno::PERM), Ok(())] {
            assert!(confirm(pid, signal).await.is_err());
            assert!(child.try_wait().unwrap().is_none());
        }
        child.kill().await.unwrap();
    }

    #[tokio::test]
    async fn denied_cleanup_waits_for_group_disappearance_without_signalling() {
        let mut child = Command::new("/bin/sleep")
            .arg("0.2")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = group_id(child.id().unwrap()).unwrap();
        let (cleanup, status) = tokio::join!(confirm(pid, Err(Errno::PERM)), child.wait());
        assert!(status.unwrap().success());
        assert_eq!(cleanup, Ok(()));
    }
}
