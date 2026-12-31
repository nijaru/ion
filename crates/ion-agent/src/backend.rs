//! Native execution routes. A backend is a shareable factory; the actor owns
//! the resulting conversation exclusively, including its shutdown obligation.
use std::{path::Path, pin::Pin, sync::Arc};

use crate::{
    ApprovalRequest, CancellationToken, Effort, Message, ModelProvider, ModelRef, PreToolCall,
    RuntimeError, RuntimeProfile, SessionId, ToolFacts, ToolOrigin, TurnId,
};

#[derive(Clone)]
pub enum ExecutionBackend {
    Model(Arc<dyn ModelProvider>),
    Agent(Arc<dyn AgentBackend>),
}

impl ExecutionBackend {
    /// Admission uses the same identity sample for recovery and disclosure.
    pub(crate) fn identities(&self) -> (&str, [u8; 32]) {
        use sha2::{Digest, Sha256};
        let (kind, (execution, recipient)) = match self {
            Self::Model(p) => ("native", p.routing_identities()),
            Self::Agent(p) => {
                let id = p.peer_id();
                ("agent", (id, id))
            }
        };
        let digest = Sha256::new()
            .chain_update(b"ion destination v1:")
            .chain_update(kind)
            .chain_update(b":")
            .chain_update(recipient)
            .finalize();
        (execution, digest.into())
    }

    /// A journal may retain this fingerprint, never raw endpoint or account data.
    pub fn destination(&self) -> [u8; 32] {
        self.identities().1
    }

    pub fn destinations(&self, policy: &crate::CompactionPolicy) -> ion_session::Destinations {
        ion_session::Destinations {
            primary: self.destination(),
            summary: self
                .provider()
                .and(policy.summarizer.as_ref())
                .filter(|route| route.provider.available())
                .map(|route| Self::Model(route.provider.clone()).destination()),
        }
    }

    pub fn provider(&self) -> Option<&dyn ModelProvider> {
        match self {
            Self::Model(p) => Some(p.as_ref()),
            Self::Agent(_) => None,
        }
    }

    pub(crate) fn peer_id(&self) -> Option<&str> {
        match self {
            Self::Agent(p) => Some(p.peer_id()),
            Self::Model(_) => None,
        }
    }

    pub(crate) fn available(&self) -> bool {
        self.provider().is_none_or(ModelProvider::available)
    }

    pub(crate) fn validate(
        &self,
        model: &ModelRef,
        effort: Option<Effort>,
        policy: &crate::Policy,
    ) -> Result<(), RuntimeError> {
        match self {
            Self::Model(p) => RuntimeProfile::validate_effort(p.as_ref(), model, effort),
            Self::Agent(p)
                if p.peer_id().is_empty()
                    || (!p.workspace_tools()
                        && policy.permissions != crate::HostPermissions::Unsandboxed) =>
            {
                Err(RuntimeError::InvalidConfig(
                    "External agents require a peer identity and an unsandboxed workspace".into(),
                ))
            }
            Self::Agent(_) => Ok(()),
        }
    }
}

pub type AgentFuture<'a, T, E = String> = Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>;

pub use ion_session::AgentErrorKind;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct AgentSetupError {
    pub kind: AgentErrorKind,
    pub message: String,
}

impl From<String> for AgentSetupError {
    fn from(message: String) -> Self {
        Self {
            kind: AgentErrorKind::Other,
            message,
        }
    }
}

/// Use a fixed-model peer or retain the peer's current selection when no model was specified.
pub const AGENT_DEFAULT_MODEL: &str = "default";

pub trait AgentBackend: Send + Sync {
    /// Stable, non-secret identity of the trusted endpoint and launch policy.
    fn peer_id(&self) -> &str;
    /// Opt in to submitting local calls under the actor's workspace policy.
    /// This does not sandbox a trusted backend's own process.
    fn workspace_tools(&self) -> bool {
        false
    }
    /// With a saved ID, load exactly that conversation or fail. Only `None` authorizes creation.
    fn open<'a>(
        &'a self,
        cwd: &'a Path,
        catalog: crate::CatalogHandle,
        resume: Option<&'a str>,
        cancel: CancellationToken,
    ) -> AgentFuture<'a, Box<dyn AgentSession>, AgentSetupError>;
}

pub trait AgentSession: Send + Sync {
    fn id(&self) -> &str;
    fn is_alive(&self) -> bool {
        true
    }
    fn configure<'a>(
        &'a mut self,
        model: &'a ModelRef,
        effort: Option<Effort>,
    ) -> AgentFuture<'a, (), AgentSetupError>;
    /// Validate locally without dispatching. The returned future is first polled
    /// after intent commits. It must settle once, without retries; an error then
    /// means unknown effects and must be safe to include in the journal.
    fn prepare_prompt(
        &mut self,
        prompt: AgentPrompt,
        events: tokio::sync::mpsc::Sender<AgentEvent>,
    ) -> Result<AgentFuture<'_, AgentStop>, AgentSetupError>;
    fn close(self: Box<Self>) -> AgentFuture<'static, ()>;
}

pub struct AgentPrompt {
    pub handoff: Option<String>,
    pub inputs: Vec<Message>,
    pub cancel: CancellationToken,
    pub review: AgentReview,
}

pub enum AgentStop {
    Completed,
    Cancelled,
    Limit,
    Failed(String),
}

/// A local result, released only after the actor commits its observation.
pub struct AgentToolResult {
    pub facts: ToolFacts,
    pub text: String,
    pub images: Vec<ion_ai::ImageData>,
    pub success: bool,
}

pub enum AgentEvent {
    Text(String),
    Reasoning(String),
    /// A local proposal, not a peer observation. The actor derives the facts,
    /// commits intent, runs the tool and commits its evidence before replying.
    Invoke {
        tool: String,
        args: serde_json::Value,
        cancel: CancellationToken,
        /// Returns the committed result, or a pre-dispatch refusal.
        reply: tokio::sync::oneshot::Sender<Result<AgentToolResult, String>>,
    },
    Tool {
        id: String,
        tool: Option<String>,
        facts: Option<ToolFacts>,
        output: Option<String>,
        /// Absent while running, true on observed success, false on failure.
        success: Option<bool>,
    },
}

/// One prompt's approval authority. Never translate a host decision into a
/// persistent permission or approve an abbreviated action.
pub struct AgentReview {
    pub(crate) profile: Arc<RuntimeProfile>,
    pub(crate) session: SessionId,
    pub(crate) turn: TurnId,
    pub(crate) cancel: CancellationToken,
}

impl AgentReview {
    pub async fn approve(&self, call_id: String, tool: String, args: serde_json::Value) -> bool {
        let Some(host) = &self.profile.approval else {
            return false;
        };
        let call = PreToolCall {
            origin: ToolOrigin::Proposed,
            turn: self.turn,
            idx: 0,
            call_id,
            parent: None,
            tool,
            args,
        };
        let request = ApprovalRequest {
            call: &call,
            reason: "External agent requests permission for this action",
            session: &self.session,
            cwd: self.profile.cwd(),
            cancel: &self.cancel,
        };
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => false,
            result = crate::hook::invoke("approval", || host.approve(request)) => result.unwrap_or(false) && !self.cancel.is_cancelled(),
        }
    }
}
