//! Application-lifetime custody, separate from Session control.
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use anyhow::{Context, Result, ensure};
use futures_util::future::join_all;
use ion_ai::BoxFuture;
use ion_core::{ToolRegistration, ToolSource};
use tokio::{
    sync::{Mutex as AsyncMutex, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{BackgroundOwner, McpTools, ProcessOwner};

const MAX_MCP_WORKSPACES: usize = 32;

/// ToolSets and delegated recipes hold this lease. The manager's own workers
/// hold only the manager, so internal tasks cannot keep the last lease alive.
pub(super) struct WorkspaceMcp {
    tools: Arc<McpTools>,
    _released: oneshot::Sender<()>,
}

impl WorkspaceMcp {
    pub(super) fn tools(&self) -> &Arc<McpTools> {
        &self.tools
    }
}

impl ToolSource for WorkspaceMcp {
    fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
        self.tools.clone().registrations()
    }

    fn deferred_pending(&self) -> bool {
        self.tools.deferred_pending()
    }

    fn wait_for_deferred(&self) -> BoxFuture<'_, ()> {
        self.tools.wait_for_deferred()
    }

    fn refresh(self: Arc<Self>, stop: CancellationToken) -> BoxFuture<'static, Vec<String>> {
        Box::pin(async move { self.tools.clone().refresh(stop).await })
    }
}

#[derive(Default)]
struct McpScopes {
    closed: bool,
    managers: Vec<Arc<ManagedMcp>>,
}

struct ManagedMcp {
    tools: Arc<McpTools>,
    users: Weak<WorkspaceMcp>,
    join: AsyncMutex<McpJoin>,
}

struct McpJoin {
    task: JoinHandle<Result<()>>,
    outcome: Option<std::result::Result<(), String>>,
}

impl ManagedMcp {
    async fn join(&self) -> std::result::Result<(), String> {
        let mut join = self.join.lock().await;
        if join.outcome.is_none() {
            join.outcome = Some(match (&mut join.task).await {
                Ok(result) => result.map_err(|error| format!("{error:#}")),
                Err(error) => Err(format!("workspace MCP retirement task failed: {error}")),
            });
        }
        join.outcome
            .as_ref()
            .expect("joined retirement outcome")
            .clone()
    }
}

/// Captured by the outer application, not serialized or inferred from history.
/// Holding this owner does not itself install capabilities in a runtime.
pub struct ApplicationOwner {
    background: Arc<BackgroundOwner>,
    processes: Arc<ProcessOwner>,
    completions: Arc<crate::completion::CompletionRegistry>,
    mcp: Mutex<McpScopes>,
    mcp_stop: CancellationToken,
}

impl ApplicationOwner {
    pub fn new(background: Arc<BackgroundOwner>, processes: Arc<ProcessOwner>) -> Self {
        Self {
            background,
            processes,
            completions: Arc::default(),
            mcp: Mutex::default(),
            mcp_stop: CancellationToken::new(),
        }
    }

    pub(crate) fn completions(&self) -> &Arc<crate::completion::CompletionRegistry> {
        &self.completions
    }

    pub fn background(&self) -> &Arc<BackgroundOwner> {
        &self.background
    }

    pub fn processes(&self) -> &Arc<ProcessOwner> {
        &self.processes
    }

    fn mcp(&self) -> MutexGuard<'_, McpScopes> {
        self.mcp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn own_mcp(&self, tools: Arc<McpTools>) -> Result<Arc<WorkspaceMcp>> {
        let mut scope = self.mcp();
        ensure!(!scope.closed, "application MCP scope is closed");
        if let Some(existing) = scope
            .managers
            .iter()
            .find(|manager| manager.tools.same_workspace(&tools))
        {
            if existing.tools.same_scope(&tools)
                && !existing.tools.is_closed()
                && let Some(users) = existing.users.upgrade()
            {
                return Ok(users);
            }
            anyhow::bail!(
                "prior MCP environment for the workspace is still in use or retiring; join detached work before loading changed definitions"
            );
        }
        ensure!(
            scope.managers.len() < MAX_MCP_WORKSPACES,
            "too many retained workspace MCP environments; finish detached work or restart Ion"
        );
        let handle = tokio::runtime::Handle::try_current()
            .context("workspace MCP requires a Tokio runtime")?;
        let (released, last_user) = oneshot::channel();
        let users = Arc::new(WorkspaceMcp {
            tools: tools.clone(),
            _released: released,
        });
        let stop = self.mcp_stop.clone();
        let manager = tools.clone();
        let task = handle.spawn(async move {
            tokio::select! {
                _ = last_user => {},
                _ = stop.cancelled() => {},
            }
            manager.shutdown().await
        });
        scope.managers.push(Arc::new(ManagedMcp {
            tools,
            users: Arc::downgrade(&users),
            join: AsyncMutex::new(McpJoin {
                task,
                outcome: None,
            }),
        }));
        Ok(users)
    }

    /// Join retirement of any released scope before admitting a replacement.
    /// Retained children keep theirs; a failed cleanup continues to fence reuse.
    pub(crate) async fn reap_mcp(&self) -> Result<()> {
        let released = self
            .mcp()
            .managers
            .iter()
            .filter(|scope| scope.users.strong_count() == 0)
            .cloned()
            .collect();
        self.join_mcp(released).await
    }

    async fn join_mcp(&self, managers: Vec<Arc<ManagedMcp>>) -> Result<()> {
        let outcomes = join_all(managers.iter().map(|scope| scope.join())).await;
        let mut errors = Vec::new();
        let mut scope = self.mcp();
        for (joined, result) in managers.iter().zip(outcomes) {
            match result {
                Ok(()) => scope
                    .managers
                    .retain(|manager| !Arc::ptr_eq(manager, joined)),
                Err(error) => errors.push(error),
            }
        }
        ensure!(
            errors.is_empty(),
            "workspace MCP cleanup failed: {}",
            errors.join("; ")
        );
        Ok(())
    }

    /// Close admission paths before awaiting any resource family.
    pub fn request_shutdown(&self) {
        self.mcp().closed = true;
        self.completions.close();
        self.background.request_shutdown();
        self.processes.request_shutdown();
    }

    /// Cancelling a borrowed join does not cancel any retained owner.
    pub async fn join_shutdown(&self) -> Result<()> {
        self.request_shutdown();
        let (children, processes) = tokio::join!(
            self.background.join_shutdown(),
            self.processes.join_shutdown()
        );
        self.mcp_stop.cancel();
        let managers = self.mcp().managers.clone();
        let mcp = self.join_mcp(managers).await;
        match (children, processes, mcp) {
            (Ok(()), Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(()), Ok(())) => Err(error.into()),
            (Ok(()), Err(error), Ok(())) | (Ok(()), Ok(()), Err(error)) => Err(error),
            (children, processes, mcp) => {
                let errors = [
                    children
                        .err()
                        .map(|error| format!("child shutdown: {error:#}")),
                    processes
                        .err()
                        .map(|error| format!("process shutdown: {error:#}")),
                    mcp.err().map(|error| format!("MCP shutdown: {error:#}")),
                ];
                Err(anyhow::anyhow!(
                    errors.into_iter().flatten().collect::<Vec<_>>().join("; ")
                ))
            }
        }
    }
}

impl Drop for ApplicationOwner {
    fn drop(&mut self) {
        self.request_shutdown();
        self.mcp_stop.cancel();
    }
}
