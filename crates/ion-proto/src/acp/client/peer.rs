pub(super) mod diagnostics;

use std::{io, process::Stdio, time::Duration};

use ion_agent::process::Process;
use tokio::{
    process::{ChildStdin, ChildStdout, Command},
    task::JoinHandle,
    time::{sleep, timeout},
};

use super::{ClientConfig, TransportConfig};
use crate::ProtoError;
use diagnostics::{Report, Secrets, Tail, drain};

pub(super) const GRACE: Duration = Duration::from_millis(250);

pub(super) fn spawn(
    cfg: ClientConfig,
) -> Result<(ChildStdout, ChildStdin, Peer, TransportConfig), ProtoError> {
    let secrets = Secrets::new(&cfg.env, &cfg.mcp_servers);
    let mut cmd = Command::new(cfg.program);
    for key in cfg.env_remove {
        cmd.env_remove(key);
    }
    cmd.args(cfg.args)
        .envs(cfg.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cfg.cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = Process::spawn(&mut cmd)?;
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
            child,
            stderr,
            secrets,
        },
        TransportConfig {
            mcp_servers: cfg.mcp_servers,
            client_name: cfg.client_name,
            client_version: cfg.client_version,
            request_timeout: cfg.request_timeout,
            cancel_timeout: cfg.cancel_timeout,
            permission_policy: cfg.permission_policy,
        },
    ))
}

pub(super) struct Peer {
    child: Process,
    stderr: JoinHandle<Tail>,
    pub(super) secrets: Secrets,
}

impl Peer {
    pub(super) async fn wait_exit(&mut self) {
        if self.child.wait_exit().await.is_err() {
            // Observation failure isn't a disconnect. Let shutdown drive cleanup.
            std::future::pending::<()>().await;
        }
    }

    pub(super) async fn finish(mut self) -> Report {
        let _ = timeout(GRACE, self.child.wait_exit()).await;
        if self.child.terminate() {
            // Even after leader exit, descendants get the full grace period.
            sleep(GRACE).await;
        }
        let result = self.child.finish().await;
        let mut err = result.cleanup.err();
        let status = match result.status {
            Ok(status) => Some(status),
            Err(e) => {
                err.get_or_insert(e);
                None
            }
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
