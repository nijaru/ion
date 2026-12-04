//! Durable Session entry schema and public inspection records.

use super::*;
use crate::ToolOccurrence;
use std::num::NonZeroUsize;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum SessionEntry {
    /// Optional first entry: the Session's immutable model-tool restriction.
    /// It only narrows the current host's loadout, including on future opens.
    ToolSelection {
        selection: crate::ToolSelection,
    },
    /// Select a validated historical context without rewriting execution facts.
    ContextSelected {
        head_entry: u64,
    },
    ReasoningSelected {
        reasoning: Reasoning,
    },
    ModelSelected {
        model: ModelRef,
    },
    /// Effective physical model selected for the next coding request. This is
    /// distinct from the logical Session selection and advances provider replay
    /// epochs when the physical model changes.
    EffectiveModelChanged {
        turn: u64,
        model: ModelRef,
    },
    /// The selected provider could not safely reuse older opaque continuation
    /// after a changed request context. Raw assistant facts remain intact.
    ProviderReplayRebased {
        turn: u64,
    },
    /// Provider-neutral, model-visible request context at this point in the
    /// Session. Execution routes remain request-bound host state and are never
    /// persisted here.
    ModelContextChanged {
        turn: u64,
        context: ModelContextSnapshot,
    },
    UserShellAdmitted {
        command: String,
        exclude_from_context: bool,
    },
    UserShellSettled {
        /// Sequence of the admitted command, never a host-supplied identity.
        admission_entry: u64,
        outcome: UserShellOutcome,
        /// Model presentation, separate from the exact observed host result.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_text: Option<crate::ToolModelText>,
    },
    Steering {
        turn: u64,
        input: Message,
    },
    /// Automated readiness, distinct from submitted or steered user input.
    Completion {
        turn: u64,
        notices: Vec<crate::CompletionNotice>,
    },
    /// Observed usage that did not become an accepted assistant or compaction.
    /// No provisional content or effect intent enters history through this fact.
    UncommittedUsage {
        purpose: ModelUsagePurpose,
        execution: ModelExecution,
        usage: Usage,
    },
    /// Provider usage from a best-effort prompt-cache refresh. This is an
    /// accounting fact only and never enters model context.
    CacheWarm {
        turn: u64,
        execution: ModelExecution,
        #[serde(default = "Usage::unknown")]
        usage: Usage,
    },
    Compacted {
        through_entry: u64,
        summary: String,
        /// Original inputs retained alongside this summary. Absence means no
        /// retained inputs, preserving historical request/replay prefixes.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        retained_inputs: Vec<u64>,
        execution: ModelExecution,
        #[serde(default = "Usage::unknown")]
        usage: Usage,
    },
    TurnStarted {
        turn: u64,
        input: Message,
        model: ModelRef,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        completion: Vec<crate::CompletionNotice>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestKey>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recovery: Option<RecoveryBinding>,
    },
    /// Explicit continuation admitted against this exact prior checkpoint.
    TurnResumed {
        turn: u64,
        checkpoint: u64,
    },
    Assistant {
        turn: u64,
        message: Message,
        tool_activities: Vec<StoredToolActivity>,
        execution: ModelExecution,
        #[serde(default = "Usage::unknown")]
        usage: Usage,
        #[serde(default = "completed_termination")]
        termination: ResponseTermination,
    },
    ToolResult {
        turn: u64,
        result: crate::ToolSettlement,
    },
    ChildToolAdmitted {
        turn: u64,
        intent: crate::ChildIntent,
    },
    ChildToolResult {
        turn: u64,
        parent: crate::ToolOccurrence,
        child: usize,
        outcome: crate::ChildOutcome,
    },
    /// Parent relationship intent, committed before child materialization.
    DelegationAdmitted {
        record: crate::DelegationRecord,
    },
    DelegationTransferred {
        run: uuid::Uuid,
        owner: uuid::Uuid,
    },
    DelegationSettled {
        run: uuid::Uuid,
        outcome: crate::DelegationOutcome,
    },
    /// Actual request binding; a reused conversation retains earlier bindings.
    ChildSessionOf {
        record: crate::DelegationRecord,
    },
    TurnEnded {
        turn: u64,
        reason: TurnEndReason,
    },
}

/// Request purpose, independent of whether its output passed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelUsagePurpose {
    Assistant,
    Compaction,
}

/// A joined host result with an optional, separately bounded model view.
/// Opaque executors can return a `ToolOutput` without proposing a model view.
pub struct UserShellObservation {
    pub(super) output: crate::ToolOutput,
    pub(super) model_text: Option<crate::ToolModelText>,
}

impl UserShellObservation {
    /// Keep the supplied text only when it fits the same delivery budget as
    /// a model-run tool result. The original observation is never replaced.
    pub fn with_model_text(
        output: crate::ToolOutput,
        model_text: crate::ToolModelText,
        limits: crate::AgentLimits,
    ) -> Self {
        let fits = crate::json_size::encoded_len(&model_text.text)
            .is_ok_and(|bytes| bytes <= limits.model_tool_output_budget());
        Self {
            output,
            model_text: fits.then_some(model_text),
        }
    }
}

impl From<crate::ToolOutput> for UserShellObservation {
    fn from(output: crate::ToolOutput) -> Self {
        Self {
            output,
            model_text: None,
        }
    }
}

/// An observed host result is distinct from closure after lost observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UserShellOutcome {
    Observed { output: crate::ToolOutput },
    Unknown,
}

impl UserShellOutcome {
    pub fn unknown_notice() -> &'static str {
        "Shell result was not committed; external effect unknown. Inspect the working directory before retrying."
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelContextSnapshot {
    pub instructions: String,
    pub tools: Vec<ToolSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredToolActivity {
    pub call_id: String,
    pub activity: ToolActivity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndReason {
    Completed,
    Cancelled,
    Interrupted,
    Failed(String),
}

impl TurnEndReason {
    pub(crate) fn output_limit_reached() -> Self {
        Self::Failed("output_limit_reached".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkPoint {
    BeforeTurn(u64),
    AfterTurn(u64),
}

/// Foreground work without a committed end or shell observation at this cut.
/// This does not report liveness, dispatch, rollback, or permission to retry.
/// Machine readers use the stable call occurrence. Terminal presentation
/// substitutes its selection-local tool number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnfinishedWork<Target = ToolOccurrence> {
    Turn {
        turn: u64,
        pending_tools: Option<PendingToolEvidence<Target>>,
    },
    Shell {
        admission_entry: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PendingToolEvidence<Target = ToolOccurrence> {
    pub count: NonZeroUsize,
    /// First call without a committed result, in the selected tool order.
    pub first: Target,
}

/// Coherent operational status without reading or cloning conversation history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionStatus {
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
    pub reasoning: Reasoning,
    pub entries: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    pub id: uuid::Uuid,
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
    pub entries: Vec<SessionEntry>,
    /// Complete selected model-facing path, without applying compaction.
    /// Use `Session::context_messages` for the current request working context.
    pub messages: Vec<Message>,
    /// Original entry coordinates on the selected context path, in order.
    pub context_path: Vec<u64>,
    pub unfinished: Option<UnfinishedWork>,
    pub last_end: Option<(u64, TurnEndReason)>,
    pub last_model: Option<ModelRef>,
    pub reasoning: Reasoning,
    pub last_effective_model: Option<ModelRef>,
    pub last_context: Option<ModelContextSnapshot>,
    pub compacted_through: Option<u64>,
    pub last_execution: Option<ModelExecution>,
    pub last_usage: Option<Usage>,
}

/// One recorded Turn's projected input and whether it has a committed end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnListing<T> {
    pub turn: u64,
    pub input: T,
    pub ended: bool,
}

#[derive(Debug, Clone)]
pub struct TurnSummary {
    pub turn: u64,
    pub reasoning: Reasoning,
    pub input: Message,
    pub model: ModelRef,
    pub end: Option<TurnEndReason>,
}

/// Header-only discovery. The journal has not been validated.
#[derive(Debug, PartialEq, Eq)]
pub struct SessionLocation {
    pub id: uuid::Uuid,
    pub cwd: Option<PathBuf>,
    /// Recorded activity on native journals, if any.
    pub activity_at: Option<std::time::SystemTime>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SessionMetadata {
    pub id: uuid::Uuid,
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
    pub last_model: Option<ModelRef>,
    pub turns: usize,
    pub first_input: Option<SessionInputPreview>,
    /// Bounded preview of the most recent Turn input with text in the journal.
    pub latest_prompt: Option<String>,
    /// Recorded activity sampled from the same cut as the validated history.
    pub activity_at: Option<std::time::SystemTime>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SessionInputPreview {
    Prompt { text: Option<String> },
    Shell { command: String, excluded: bool },
}

pub(crate) fn valid_user_message(message: &Message) -> bool {
    message.role == Role::User
        && message.provider_replay.is_none()
        && !message.content.is_empty()
        && message.content.iter().all(|part| match part {
            Content::Text(_) => true,
            Content::Image(image) => image.validate().is_ok(),
            Content::Thinking(_) | Content::ToolCall(_) | Content::ToolResult(_) => false,
        })
        && message.content.iter().any(|part| match part {
            Content::Text(text) => !text.trim().is_empty(),
            Content::Image(_) => true,
            Content::Thinking(_) | Content::ToolCall(_) | Content::ToolResult(_) => false,
        })
}
