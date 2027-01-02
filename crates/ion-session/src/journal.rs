mod fold;
mod mem;
mod scratch;
pub use scratch::Scratchpad;

use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use ion_ai::{ImageData, Message, StopReason, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    ArtifactRef, AttemptId, OccurrenceId, RequestKey, Seq, SessionId, ToolEvidence, TurnId, WallMs,
    machine::Authority,
};

pub use fold::fold_head;
pub use fold::validate_tool_batch;
pub(crate) use fold::{apply_entry, calls, tool_calls, validate_cut};
pub use mem::MemJournal;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayPolicy {
    #[default]
    Unsafe,
    Idempotent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolStatus {
    Ok,
    /// The call returned a handle, not the command's exit status.
    Yielded,
    /// Cancellation was requested but termination has not been observed.
    StopRequested,
    Error,
    Skipped,
    Unknown,
    /// Execution started and was stopped with confirmed cleanup. Effects may remain.
    Interrupted,
}

/// Successful file operations, newest first within each group. Legacy
/// checkpoints have only prose; never infer successful edits from that text.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointFiles {
    pub modified: Vec<String>,
    pub read: Vec<String>,
}

impl CheckpointFiles {
    pub fn is_empty(&self) -> bool {
        self.modified.is_empty() && self.read.is_empty()
    }
}

/// A bounded observation from a settled tool call, independent of summary prose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionNote {
    pub seq: Seq,
    pub tool: String,
    pub status: ToolStatus,
    pub target: String,
    pub excerpt: String,
}

impl ToolStatus {
    /// A provisional command receipt is a valid response to the tool call.
    pub fn is_error(self) -> bool {
        !matches!(self, Self::Ok | Self::Yielded | Self::StopRequested)
    }

    /// Preserve uncertainty on protocols with only success and failure outcomes.
    pub fn result_text(self, text: Cow<'_, str>) -> Cow<'_, str> {
        if self == Self::Unknown {
            format!("Tool outcome unknown; verify before retrying.\n{text}").into()
        } else {
            text
        }
    }
}

/// Failure before a peer prompt was dispatched. The saved conversation is still authoritative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentErrorKind {
    AuthRequired,
    SessionNotFound,
    ResumeUnsupported,
    UnsupportedEffort(ion_ai::Effort),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnOutcome {
    Completed,
    Stopped,
    Failed(String),
    MaxTokens,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactRequest {
    pub instructions: Option<String>,
    pub continue_after_compaction: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scheduled {
    AfterBatch(CompactRequest),
    AfterTurn(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptOrigin {
    Continuation,
    // The user submission itself supplies the journal tag.
    #[serde(untagged)]
    User(UserPrompt),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserPrompt {
    #[serde(rename = "user")]
    Standard,
    /// An explicitly reviewed attachment, not eligible for text-only fallback.
    #[serde(rename = "user_image")]
    RequireImage,
}

impl PromptOrigin {
    pub(crate) fn accepts(self, input: &Message, key: Option<&RequestKey>) -> bool {
        input.is_user_input()
            && match self {
                Self::User(UserPrompt::Standard) => true,
                Self::User(UserPrompt::RequireImage) => {
                    key.is_none()
                        && input
                            .parts
                            .iter()
                            .any(|p| matches!(p, ion_ai::ContentPart::Image(_)))
                }
                Self::Continuation => key.is_none(),
            }
    }
}

impl Default for PromptOrigin {
    fn default() -> Self {
        Self::User(UserPrompt::Standard)
    }
}

/// A peer session belongs to one Ion journal, not to forks of its history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentBinding {
    pub owner: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub provider: ion_ai::ProviderId,
    pub peer_id: String,
    pub external_session_id: String,
}

/// Marks an Ion-managed occurrence on both intent and result. An intent can
/// survive a lost commit acknowledgement even if dispatch never happened.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentExecution {
    #[serde(default, skip_serializing_if = "ToolEvidence::is_empty")]
    pub evidence: ToolEvidence,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageData>,
}

/// Peer observations and Ion-managed tool transitions. A peer report alone
/// cannot authorize a local call or establish publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentUpdate {
    Text(String),
    Reasoning(String),
    Tool {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        occ: Option<OccurrenceId>,
        id: String,
        tool: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        facts: Option<Box<crate::ToolFacts>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ToolStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution: Option<Box<AgentExecution>>,
        output: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    /// User-approved history for a new conversation. Never a turn or a prompt.
    Handoff {
        excerpt: String,
    },
    ModelSelected {
        model: ion_ai::ModelRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        destination: Option<crate::Destinations>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_id: Option<String>,
    },
    /// A single-use dispatch intent. A crash beyond this cut is ambiguous.
    AgentPrompt {
        turn: TurnId,
        attempt: AttemptId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<AgentBinding>,
    },
    AgentSetupFailed {
        turn: TurnId,
        attempt: AttemptId,
        reason: AgentErrorKind,
    },
    AgentInterrupted {
        turn: TurnId,
        attempt: AttemptId,
    },
    AgentProgress {
        turn: TurnId,
        attempt: AttemptId,
        update: AgentUpdate,
    },
    TurnStarted {
        turn: TurnId,
        #[serde(default)]
        origin: PromptOrigin,
        key: Option<RequestKey>,
        input: Message,
        wall_ms: WallMs,
    },
    OperatorStarted {
        turn: TurnId,
        call: OperatorCall,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        facts: Option<Box<crate::ToolFacts>>,
        wall_ms: WallMs,
    },
    SteerAdmitted {
        turn: TurnId,
        key: Option<RequestKey>,
        input: Message,
        wall_ms: WallMs,
    },
    /// Continue conversations across a checkpoint without replaying bodies.
    OpenQuestions {
        turn: TurnId,
        questions: Vec<crate::Mail>,
    },
    MessageIntent {
        turn: TurnId,
        occ: OccurrenceId,
        mail: crate::Mail,
    },
    AgentMessage {
        turn: TurnId,
        mail: crate::Mail,
        input: Message,
    },
    /// A tool handed a run to its session. The originating tool can now finish.
    Delegated {
        turn: TurnId,
        occ: OccurrenceId,
        run: String,
        session: SessionId,
    },
    AgentReport {
        turn: TurnId,
        run: String,
        session: SessionId,
        status: ToolStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<crate::ReportInfo>,
        input: Message,
    },
    /// A failed or interrupted turn must join outstanding work before settling.
    TurnJoining {
        turn: TurnId,
        outcome: TurnOutcome,
    },
    /// Guidance incorporated before the first provider dispatch.
    SteeringApplied {
        turn: TurnId,
        attempt: AttemptId,
    },
    AssistantCommitted {
        turn: TurnId,
        attempt: AttemptId,
        input_rev: Seq,
        msg: Message,
        /// In occurrence order, including rejected calls. Empty in older journals.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        facts: Vec<crate::ToolFacts>,
        stop: StopReason,
        usage: Option<Usage>,
        response_id: Option<String>,
    },
    ModelAborted {
        turn: TurnId,
        attempt: AttemptId,
    },
    ToolIntent {
        turn: TurnId,
        generation: u64,
        occ: OccurrenceId,
        call_id: String,
        tool: String,
        args: Value,
        replay: ReplayPolicy,
    },
    ToolResult {
        turn: TurnId,
        occ: OccurrenceId,
        call_id: String,
        tool: String,
        status: ToolStatus,
        model_view: String,
        #[serde(default, skip_serializing_if = "ToolEvidence::is_empty")]
        evidence: ToolEvidence,
        artifact: Option<ArtifactRef>,
        images: Vec<ImageData>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compact: Option<CompactRequest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scratch: Option<Scratchpad>,
    },
    ChildToolIntent {
        turn: TurnId,
        generation: u64,
        parent: OccurrenceId,
        tool: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        facts: Option<Box<crate::ToolFacts>>,
        args: Value,
        replay: ReplayPolicy,
    },
    ChildToolObserved {
        turn: TurnId,
        occ: OccurrenceId,
        status: ToolStatus,
        model_view: String,
        #[serde(default, skip_serializing_if = "ToolEvidence::is_empty")]
        evidence: ToolEvidence,
        artifact: Option<ArtifactRef>,
    },
    AuthorityUpdated {
        turn: TurnId,
        attempt: AttemptId,
        authority: Authority,
    },
    ModelContext {
        turn: TurnId,
        attempt: AttemptId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        change: Option<Box<ion_ai::ContextChange>>,
    },
    ContextPruned {
        turn: TurnId,
        attempt: AttemptId,
        keep_from: Seq,
        // Legacy retries signed the excerpt-only projection.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        summarize: bool,
    },
    Compaction {
        covered_through: Seq,
        summary: String,
        pinned: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        recent: Vec<ExecutionNote>,
        /// Original input excerpts carried across cuts. Local prose includes its own
        /// quotes; only generated prose needs them appended for display.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        recent_inputs: Vec<String>,
        #[serde(default, skip_serializing_if = "CheckpointFiles::is_empty")]
        files: CheckpointFiles,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<Box<ion_ai::CheckpointProof>>,
        /// A local excerpt replaced the requested summary. Never infer this from prose.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        local_fallback: bool,
    },
    TurnResumed {
        turn: TurnId,
        authority: Authority,
        generation: u64,
        wall_ms: WallMs,
    },
    TurnStopRequested {
        turn: TurnId,
        wall_ms: WallMs,
    },
    TurnEnded {
        turn: TurnId,
        outcome: TurnOutcome,
        wall_ms: WallMs,
    },
}

impl Entry {
    pub(crate) fn artifact(&self) -> Option<&ArtifactRef> {
        match self {
            Self::ToolResult { artifact, .. } | Self::ChildToolObserved { artifact, .. } => {
                artifact.as_ref()
            }
            _ => None,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::AgentPrompt { .. } => "agent_prompt",
            Self::AgentSetupFailed { .. } => "agent_setup_failed",
            Self::AgentInterrupted { .. } => "agent_interrupted",
            Self::AgentProgress { .. } => "agent_progress",
            Self::TurnStarted { .. } => "turn_started",
            Self::OperatorStarted { .. } => "operator_started",
            Self::SteerAdmitted { .. } => "steer_admitted",
            Self::OpenQuestions { .. } => "open_questions",
            Self::MessageIntent { .. } => "message_intent",
            Self::AgentMessage { .. } => "agent_message",
            Self::Delegated { .. } => "delegated",
            Self::AgentReport { .. } => "agent_report",
            Self::TurnJoining { .. } => "turn_joining",
            Self::SteeringApplied { .. } => "steering_applied",
            Self::AssistantCommitted { .. } => "assistant_committed",
            Self::ModelAborted { .. } => "model_aborted",
            Self::ToolIntent { .. } => "tool_intent",
            Self::ToolResult { evidence, .. } if evidence.reply().is_some() => "final_reply",
            Self::ToolResult { .. } => "tool_result",
            Self::ChildToolIntent { .. } => "child_tool_intent",
            Self::ChildToolObserved { .. } => "child_tool_observed",
            Self::AuthorityUpdated { .. } => "authority_updated",
            Self::ModelContext { .. } => "model_context",
            Self::ContextPruned { .. } => "context_pruned",
            Self::Handoff { .. } => "handoff",
            Self::ModelSelected { .. } => "model_selected",
            Self::Compaction { .. } => "compaction",
            Self::TurnResumed { .. } => "turn_resumed",
            Self::TurnStopRequested { .. } => "turn_stop_requested",
            Self::TurnEnded { .. } => "turn_ended",
        }
    }

    pub(crate) fn admission(&self) -> Option<(&RequestKey, AdmissionKind, &Message, TurnId)> {
        match self {
            Self::TurnStarted {
                turn,
                key,
                input,
                origin: PromptOrigin::User(UserPrompt::Standard),
                ..
            } => key
                .as_ref()
                .map(|key| (key, AdmissionKind::Start, input, *turn)),
            Self::SteerAdmitted {
                turn, key, input, ..
            } => key
                .as_ref()
                .map(|key| (key, AdmissionKind::Steer(*turn), input, *turn)),
            _ => None,
        }
    }

    pub(crate) fn activity(&self) -> Option<WallMs> {
        match self {
            Self::TurnStarted { wall_ms, .. }
            | Self::OperatorStarted { wall_ms, .. }
            | Self::SteerAdmitted { wall_ms, .. }
            | Self::TurnResumed { wall_ms, .. }
            | Self::TurnStopRequested { wall_ms, .. }
            | Self::TurnEnded { wall_ms, .. } => Some(*wall_ms),
            _ => None,
        }
    }

    pub fn turn(&self) -> Option<TurnId> {
        match self {
            Self::AgentPrompt { turn, .. }
            | Self::AgentSetupFailed { turn, .. }
            | Self::AgentInterrupted { turn, .. }
            | Self::AgentProgress { turn, .. }
            | Self::TurnStarted { turn, .. }
            | Self::OperatorStarted { turn, .. }
            | Self::SteerAdmitted { turn, .. }
            | Self::OpenQuestions { turn, .. }
            | Self::MessageIntent { turn, .. }
            | Self::AgentMessage { turn, .. }
            | Self::Delegated { turn, .. }
            | Self::AgentReport { turn, .. }
            | Self::TurnJoining { turn, .. }
            | Self::SteeringApplied { turn, .. }
            | Self::AssistantCommitted { turn, .. }
            | Self::ModelAborted { turn, .. }
            | Self::AuthorityUpdated { turn, .. }
            | Self::ChildToolIntent { turn, .. }
            | Self::ChildToolObserved { turn, .. }
            | Self::ToolIntent { turn, .. }
            | Self::ToolResult { turn, .. }
            | Self::ModelContext { turn, .. }
            | Self::ContextPruned { turn, .. }
            | Self::TurnResumed { turn, .. }
            | Self::TurnStopRequested { turn, .. }
            | Self::TurnEnded { turn, .. } => Some(*turn),
            Self::Compaction { .. } | Self::ModelSelected { .. } | Self::Handoff { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub seq: Seq,
    pub entry: Entry,
}

impl Record {
    /// Initial receipt to index for a keyed start or steer. On lookup, fill
    /// `ended` from the matching turn's eventual [`Entry::TurnEnded`] record.
    pub fn admission_receipt(&self) -> Option<KeyReceipt> {
        let (key, kind, input, turn) = self.entry.admission()?;
        Some(KeyReceipt {
            key: key.clone(),
            seq: self.seq,
            turn,
            input_hash: input_hash(kind, input),
            ended: None,
        })
    }

    /// External streams keep the cursor, not private instructions and declarations.
    pub fn redact(&mut self) {
        if let Entry::AgentPrompt { binding, .. } = &mut self.entry {
            *binding = None;
        }
        if let Entry::ToolResult { scratch, .. } = &mut self.entry {
            *scratch = None;
        }
        if let Entry::Compaction { proof, .. } = &mut self.entry {
            *proof = None;
        }
        if let Entry::ModelContext { change, .. } = &mut self.entry {
            *change = None;
        }
    }

    pub(crate) fn into_public(mut self) -> Self {
        self.redact();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyReceipt {
    pub key: RequestKey,
    pub seq: Seq,
    pub turn: TurnId,
    pub input_hash: [u8; 32],
    pub ended: Option<TurnOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The exact records accepted by the journal, in sequence order. Like
    /// `records_from`, these include private context until redacted.
    Applied(Vec<Record>),
    Existing(KeyReceipt),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum AdmissionKind {
    Start,
    Steer(TurnId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPlan {
    pub session: SessionId,
    pub expected_rev: Seq,
    pub entries: Vec<Entry>,
}

impl CommitPlan {
    pub fn new(head: &JournalHead, entries: Vec<Entry>) -> Self {
        Self {
            session: head.session.clone(),
            expected_rev: head.rev,
            entries,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JournalError {
    #[error("stale revision: expected {expected:?}, got {actual:?}")]
    StaleRev { expected: Seq, actual: Seq },
    #[error("commit outcome uncertain: {0}")]
    CommitUncertain(String),
    #[error("request key already used for different input: {key:?}")]
    KeyConflict { key: RequestKey },
    #[error("invalid journal transition: {0}")]
    InvalidTransition(String),
    #[error("journal writer is fenced")]
    Fenced,
    #[error("journal writer lease is held")]
    LeaseHeld,
    #[error("journal busy: {0}")]
    Busy(String),
    #[error("journal storage: {0}")]
    Storage(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorCall {
    pub tool: String,
    pub args: Value,
    pub include_in_context: bool,
}

impl OperatorCall {
    pub(crate) fn queued(&self, seq: Seq) -> QueuedCall {
        QueuedCall {
            occ: OccurrenceId { seq, idx: 0 },
            call_id: format!("operator-{}", seq.0),
            tool: self.tool.clone(),
            args: self.args.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedCall {
    pub occ: OccurrenceId,
    pub call_id: String,
    pub tool: String,
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingIntent {
    pub generation: u64,
    pub occ: OccurrenceId,
    pub call_id: String,
    pub tool: String,
    pub args: Value,
    pub replay: ReplayPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildIntent {
    pub(crate) tool: String,
    pub(crate) parent: OccurrenceId,
    pub(crate) root: OccurrenceId,
    pub(crate) generation: u64,
}

/// The initiating tool can settle before the run reports or its owner is lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationSource {
    pub session: SessionId,
    pub tool: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTurnSummary {
    pub turn: TurnId,
    /// Last revision before this turn's admission, including any prior checkpoint.
    pub settled_through: Seq,
    pub prompt: Option<PromptOrigin>,
    pub next_attempt: AttemptId,
    pub stopping: bool,
    pub generation: u64,
    pub pending_intents: BTreeMap<OccurrenceId, Arc<PendingIntent>>,
    pub(crate) facts: Arc<[crate::ToolFacts]>,
    pub(crate) children: BTreeMap<OccurrenceId, ChildIntent>,
    pub(crate) nested_roots: std::collections::BTreeSet<OccurrenceId>,
    pub unstarted_calls: BTreeMap<OccurrenceId, QueuedCall>,
    pub delegations: BTreeMap<String, DelegationSource>,
    pub(crate) joining: Option<TurnOutcome>,
    pub(crate) mail: crate::mail::Exchange,
    pub quiet_pending: bool,
    pub steer_pending: bool,
    pub(crate) compact: Option<Scheduled>,
    pub(crate) unknown_tools: Vec<OccurrenceId>,
    pub(crate) unknown_report: bool,
    pub(crate) final_reply: bool,
    pub last_attempt_input_rev: Seq,
    pub context_pruned: bool,
    pub(crate) keep_from: Option<Seq>,
    pub(crate) authority: Option<Authority>,
    pub(crate) unrecovered: usize,
    pub(crate) assistant_stop: Option<StopReason>,
    pub(crate) model_aborted: bool,
    pub in_flight_attempt: Option<AttemptId>,
    pub agent_prompt: Option<Seq>,
    /// The prompt worker serializes local calls. Recovery settles, never retries, this one.
    pub(crate) agent_tool: Option<Arc<AgentUpdate>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalHead {
    pub session: SessionId,
    pub rev: Seq,
    pub next_turn: TurnId,
    pub last_activity_ms: Option<WallMs>,
    pub active: Option<Arc<ActiveTurnSummary>>,
    pub authority_hash: Option<[u8; 32]>,
    pub model_context: Option<Arc<ion_ai::ModelContext>>,
    pub scratch: Scratchpad,
    pub agent: Option<Arc<AgentBinding>>,
    pub(crate) covered: Seq,
}

/// Storage for one session. Custom backends can use [`prepare_commit`] to
/// validate and sequence writes and [`fold_head`] to recover from trusted records.
/// After [`JournalError::CommitUncertain`], all reads and writes on this handle
/// must return [`JournalError::Fenced`] until the journal is reopened.
pub trait Journal {
    fn head(&self) -> Result<JournalHead, JournalError>;
    fn commit(&mut self, plan: CommitPlan) -> Result<CommitOutcome, JournalError>;
    fn lookup_key(&self, key: &RequestKey) -> Result<Option<KeyReceipt>, JournalError>;
    fn records_from(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError>;
    /// Observer pages omit private context. Use records_from only for trusted replay.
    fn public_page(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        Ok(self
            .records_from(after, limit)?
            .into_iter()
            .map(Record::into_public)
            .collect())
    }
    fn all_records(&self) -> Result<Vec<Record>, JournalError> {
        self.records_from(Seq(0), usize::MAX)
    }
}

pub(crate) fn storage(err: impl std::fmt::Display) -> JournalError {
    JournalError::Storage(err.to_string())
}

pub(crate) fn input_hash(kind: AdmissionKind, input: &Message) -> [u8; 32] {
    let mut val = serde_json::json!([kind, input]);
    val.sort_all_objects();
    Sha256::digest(val.to_string()).into()
}

/// A validated proposal, not proof that anything has been stored.
#[must_use]
pub enum PreparedCommit {
    Apply {
        head: JournalHead,
        records: Vec<Record>,
    },
    Existing(KeyReceipt),
}

/// Validate a batch against a single committed snapshot without writing it.
/// `lookup` reads keyed receipts as in [`Journal::lookup_key`]; `boundary`
/// reports whether a sequence identifies an [`Entry::TurnEnded`].
///
/// On `Existing`, return the receipt without appending or repeating effects.
/// On `Apply`, atomically append all records (including private fields) and
/// update indexes only if the writer still owns this session at `head.rev`.
/// Check referenced artifacts in the backend. Install the returned head and
/// authorize effects only after commit acknowledgement. If acknowledgement
/// is lost, fence the writer and return [`JournalError::CommitUncertain`].
pub fn prepare_commit(
    head: &JournalHead,
    plan: CommitPlan,
    mut lookup: impl FnMut(&RequestKey) -> Result<Option<KeyReceipt>, JournalError>,
    mut boundary: impl FnMut(Seq) -> Result<bool, JournalError>,
) -> Result<PreparedCommit, JournalError> {
    if plan.session != head.session {
        return Err(transition("commit plan belongs to another session"));
    }
    let mut keys = std::collections::HashSet::new();
    let mut existing = None;
    for (key, kind, input, _) in plan.entries.iter().filter_map(Entry::admission) {
        if !input.is_user_input() {
            return Err(transition("invalid admission input"));
        }
        if !keys.insert(key) {
            return Err(transition("repeated request key within commit"));
        }
        if let Some(old) = lookup(key)? {
            if old.input_hash != input_hash(kind, input) {
                return Err(JournalError::KeyConflict { key: key.clone() });
            }
            existing = Some(old);
        }
    }
    if let Some(old) = existing {
        let retry = match plan.entries.as_slice() {
            [entry] => entry.admission().is_some(),
            [
                Entry::TurnStarted { turn, .. },
                Entry::TurnResumed {
                    turn: resumed,
                    generation: 1,
                    ..
                },
            ] => turn == resumed,
            [
                Entry::SteerAdmitted { turn, .. },
                Entry::SteeringApplied { turn: applied, .. },
            ] => turn == applied,
            _ => false,
        };
        return if retry {
            Ok(PreparedCommit::Existing(old))
        } else {
            Err(transition(
                "commit mixes duplicate admissions with other entries",
            ))
        };
    }
    if head.rev != plan.expected_rev {
        return Err(JournalError::StaleRev {
            expected: plan.expected_rev,
            actual: head.rev,
        });
    }
    if plan.entries.is_empty() {
        return Err(transition("empty commit"));
    }

    let mut head = head.clone();
    let mut records: Vec<Record> = Vec::with_capacity(plan.entries.len());
    for entry in plan.entries {
        // Replay sees adjacency; live tasks link turns only within one commit.
        if matches!(
            entry,
            Entry::TurnStarted {
                origin: PromptOrigin::Continuation,
                ..
            }
        ) && !matches!(
            records.last().map(|r| &r.entry),
            Some(Entry::TurnEnded {
                outcome: TurnOutcome::Completed,
                ..
            })
        ) {
            return Err(transition(
                "continuation must follow completion in the same commit",
            ));
        }
        let rec = Record {
            seq: next_seq(head.rev)?,
            entry,
        };
        apply_entry(&mut head, &rec, |seq| {
            if let Ok(i) = records.binary_search_by_key(&seq, |rec| rec.seq) {
                return Ok(matches!(records[i].entry, Entry::TurnEnded { .. }));
            }
            boundary(seq)
        })?;
        records.push(rec);
    }
    validate_cut(&head)?;
    Ok(PreparedCommit::Apply { head, records })
}

pub(crate) fn next_seq(rev: Seq) -> Result<Seq, JournalError> {
    rev.0
        .checked_add(1)
        .map(Seq)
        .ok_or_else(|| transition("sequence exhausted"))
}

pub(crate) fn transition(msg: &str) -> JournalError {
    JournalError::InvalidTransition(msg.into())
}
