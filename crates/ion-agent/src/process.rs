//! Native subprocess custody shared by shell tools and protocol peers.

use std::{io, process::ExitStatus, time::Duration};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

#[cfg(unix)]
use rustix::{
    io::Errno,
    process::{Pid, Signal, getpgrp, getpid, kill_process_group, test_kill_process_group},
};

/// Owns the only handle that can reap the leader. Pipes can move to independent
/// tasks, but neither the child nor the right to signal its group can escape.
pub struct Process {
    child: Child,
    #[cfg(unix)]
    group: Option<Group>,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

#[cfg(unix)]
struct Group {
    pid: Pid,
    // After our own successful try_wait the ID is only safe for signal-zero probes.
    reaped: bool,
}

/// A valid leader status does not prove that descendants have stopped.
pub struct Settlement {
    pub status: io::Result<ExitStatus>,
    pub cleanup: io::Result<()>,
}

impl Process {
    /// On Unix the command must start its own group (`process_group(0)` or `setsid`).
    /// The host must leave reaping exclusively to this owner: no competing waits,
    /// ignored SIGCHLD or SA_NOCLDWAIT. A non-reaping probe can detect lost
    /// custody, but cannot prevent another reaper racing the following signal.
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        // Verify after group setup but before exec. On Darwin a fast leader
        // can already be invisible to a parent's getpgid while descendants live.
        #[cfg(unix)]
        #[allow(unsafe_code)]
        // SAFETY: the hook captures nothing and only calls async-signal-safe
        // getpgrp/getpid, returning a raw OS error without allocation.
        unsafe {
            cmd.pre_exec(|| {
                if getpgrp() == getpid() {
                    Ok(())
                } else {
                    Err(Errno::INVAL.into())
                }
            });
        }
        // On Unix only this owner may signal, including on a failed wait.
        let mut child = cmd.kill_on_drop(!cfg!(unix)).spawn()?;
        #[cfg(unix)]
        let pid = child
            .id()
            .and_then(group_id)
            .ok_or_else(|| io::Error::other("invalid process group leader"))?;
        Ok(Self {
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
            #[cfg(unix)]
            group: Some(Group { pid, reaped: false }),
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
        let Some(Group { pid, reaped: false }) = self.group else {
            return Ok(true);
        };
        match waitid(WaitId::Pid(pid), W::EXITED | W::NOHANG | W::NOWAIT) {
            Ok(status) => Ok(status.is_some()),
            Err(Errno::INTR) => Ok(false),
            Err(err) => {
                if matches!(err, Errno::CHILD | Errno::SRCH) {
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
        #[cfg(unix)]
        return self.try_reap();
        #[cfg(not(unix))]
        self.child.try_wait().map(|s| s.is_some())
    }

    #[cfg(all(
        unix,
        any(
            test,
            target_os = "openbsd",
            target_os = "redox",
            target_os = "cygwin",
            target_os = "horizon"
        )
    ))]
    fn try_reap(&mut self) -> io::Result<bool> {
        let Some(group) = &mut self.group else {
            return Ok(true);
        };
        if group.reaped {
            return Ok(true);
        }
        // A status already cached by Tokio before this probe is not our reap.
        if self.child.id().is_none() {
            self.group = None;
            return Ok(true);
        }
        match self.child.try_wait() {
            Ok(status) => {
                group.reaped = status.is_some();
                Ok(group.reaped)
            }
            Err(err) => {
                self.group = None;
                Err(err)
            }
        }
    }

    pub async fn wait_exit(&mut self) -> io::Result<()> {
        while !self.exited()? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    /// Offer graceful shutdown. Only delivery warrants a grace period; the
    /// final kill and disappearance check are still required either way.
    pub fn terminate(&mut self) -> bool {
        #[cfg(unix)]
        return matches!(self.signal(Signal::TERM), Some((_, Ok(()))));
        #[cfg(not(unix))]
        false
    }

    #[cfg(unix)]
    fn signal(&mut self, signal: Signal) -> Option<(Pid, rustix::io::Result<()>)> {
        // Cancellation and Drop need not have polled exit at all. Check again
        // here; even a successful observation can reap on hosts without NOWAIT.
        self.exited().ok()?;
        let Some(Group { pid, reaped: false }) = self.group else {
            return None;
        };
        let result = kill_process_group(pid, signal);
        if result == Err(Errno::SRCH) {
            self.group = None;
        } else if signal == Signal::KILL && result.is_err() {
            let _ = self.child.start_kill();
        }
        Some((pid, result))
    }

    #[cfg(unix)]
    pub async fn finish(&mut self) -> Settlement {
        self.stdin.take();
        // Disarm synchronously before the first potentially reaping await.
        // Cancellation during wait or a later probe must never re-arm Drop.
        let signal = self.signal(Signal::KILL);
        let group = self.group.take();
        let status = self.child.wait().await;
        let cleanup = match (signal, group) {
            (Some((pid, result)), _) if status.is_ok() => confirm(pid, result).await,
            // The leader exited before we could signal. Still require the
            // group to disappear, but never send a signal to a recycled ID.
            (None, Some(Group { pid, reaped: true })) if status.is_ok() => {
                confirm(pid, Ok(())).await
            }
            _ => Err(Errno::CHILD),
        };
        Settlement {
            status,
            cleanup: cleanup.map_err(|err| {
                io::Error::other(format!("process group cleanup unconfirmed: {err}"))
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
        let _ = self.signal(Signal::KILL);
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

    #[tokio::test]
    async fn rejects_a_shared_group_before_the_program_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(dir.path())
            .args(["-c", "echo ran > marker"]);
        assert!(
            matches!(Process::spawn(&mut cmd), Err(err) if err.kind() == io::ErrorKind::InvalidInput)
        );
        assert!(!dir.path().join("marker").exists());
    }

    fn exiting_leader() -> io::Result<Process> {
        Process::spawn(
            Command::new("/bin/sh")
                .args(["-c", "exit 23"])
                .process_group(0),
        )
    }

    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    #[tokio::test]
    async fn observation_reserves_leader_until_final_signal() {
        let mut process = exiting_leader().unwrap();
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

    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    #[tokio::test]
    async fn signal_paths_check_custody_without_an_exit_poll() {
        use rustix::process::{WaitOptions, waitpid};
        for graceful in [true, false] {
            let mut process = exiting_leader().unwrap();
            let pid = process.group.as_ref().unwrap().pid;
            // Simulate an embedding host taking the wait behind Tokio's back.
            waitpid(Some(pid), WaitOptions::empty()).unwrap().unwrap();
            if graceful {
                assert!(!process.terminate());
                assert!(process.group.is_none());
            }
            let result = process.finish().await;
            assert!(result.status.is_err());
            assert!(result.cleanup.is_err());
            assert!(process.group.is_none());
        }
    }

    #[tokio::test]
    async fn reaping_exit_probe_confirms_cleanup_without_signalling() {
        let mut process = Process::spawn(
            Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .process_group(0),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !process.try_reap().unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(process.try_reap().unwrap());
        assert!(process.signal(Signal::TERM).is_none());
        let result = process.finish().await;
        assert!(result.status.unwrap().success());
        result.cleanup.unwrap();
    }

    #[tokio::test]
    async fn early_reap_disarms_signals_and_is_not_confirmation() {
        let mut process = exiting_leader().unwrap();
        process.child.wait().await.unwrap();
        let _ = process.exited();
        assert!(process.group.is_none());
        assert!(!process.terminate());
        let result = process.finish().await;
        assert_eq!(result.status.unwrap().code(), Some(23));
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
