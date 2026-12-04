//! The single journal authority for a Session and its execution facts.
//! SQLite commits related events atomically before any external effect runs.
use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};
#[cfg(test)]
use std::{fs, time::Duration};

#[cfg(any(not(target_arch = "wasm32"), test))]
use crate::operation::Executor;
use crate::operation::{IdleSession, Operation, OperationError, OperationFailure, OperationOwner};
use crate::tool_set::{ToolActivity, ToolSelection};
#[cfg(test)]
use ion_ai::ToolResult;
use ion_ai::{
    Content, IncompleteReason, Message, ModelContextChange, ModelContextState,
    ModelContextTimeline, ModelExecution, ModelRef, Reasoning, ResponseTermination, Role, ToolCall,
    ToolSpec, Usage,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

mod artifacts;
pub(crate) mod code_inspection;
mod context;
pub use artifacts::{ArtifactPage, ArtifactRef, ArtifactSink, ArtifactWriter};
mod context_index;
use context_index::{ContextIndex, working_context};
mod navigation;
#[cfg(test)]
mod navigation_tests;
pub use navigation::{ContextPoint, ContextPosition, PreparedNavigation};
mod delegation;
#[cfg(test)]
mod delegation_background_tests;
#[cfg(test)]
mod delegation_fork_tests;
#[cfg(test)]
mod delegation_resume_tests;
#[cfg(test)]
mod delegation_tests;
pub(crate) mod history;
mod presentation;
pub use presentation::{
    PresentationCursor, SessionPresentation, ToolCapturePage, ToolEvidence, ToolEvidenceCursor,
    ToolEvidenceTarget, TranscriptCursor, TranscriptPage,
};
mod projection;
mod prompt_recall;
pub use prompt_recall::MAX_RECALL_PROMPT_BYTES;
mod reconciliation;
pub use reconciliation::{JournalBookmark, JournalCut, JournalPage};
mod records;
mod recovery;
#[cfg(test)]
mod recovery_tests;
mod retirement;
mod retirements;
mod storage;
pub use retirement::SessionRetirement;
pub use retirements::SessionRetirements;
pub use storage::{SessionIo, SessionReader};
#[cfg(all(
    target_arch = "wasm32",
    target_os = "unknown",
    feature = "cloudflare-journal"
))]
mod cloudflare;
mod journal;
use journal::WorkingJournal;
#[cfg(unix)]
mod native;
#[cfg(not(unix))]
mod native {
    use super::{Path, PathBuf, SessionError};

    pub(super) enum FileBinding {}

    impl FileBinding {
        pub fn path(&self) -> &Path {
            match *self {}
        }
    }

    pub(super) fn database_path(_: &Path) -> Result<PathBuf, SessionError> {
        Err(SessionError::FilePlatformUnsupported)
    }
}
mod store;
mod submission;
#[cfg(test)]
mod submission_tests;
mod turn_write;
use crate::request::{RequestCalibration, RequestMeasurement, RequestScope};
use code_inspection::ChildRecordIndex;
use context::{ProjectedMessage, context_projection};
pub(crate) use journal::MAX_ENTRY_BYTES;
#[cfg(test)]
use journal::encode_entry;
#[cfg(unix)]
use native::OpenedStore;
use native::{FileBinding, database_path};
use projection::{
    MessageAudience, ProjectionMode, model_context_state, project, selected_messages,
    shell_message, shell_result_at, valid_model_context,
};
pub(crate) use records::valid_user_message;
pub use records::{
    ForkPoint, ModelContextSnapshot, ModelUsagePurpose, PendingToolEvidence, SessionEntry,
    SessionInputPreview, SessionLocation, SessionMetadata, SessionStatus, SessionView,
    StoredToolActivity, TurnEndReason, TurnListing, TurnSummary, UnfinishedWork,
    UserShellObservation, UserShellOutcome,
};
pub use recovery::{AuthorityScope, RecoveryBinding, RecoveryPoint, RecoveryState};
#[cfg(test)]
use store::FORMAT_VERSION;
use store::{
    Header, ReadCheckpoint, Store, configure_connection, read_entries, read_entries_through,
    read_entry, read_header,
};
pub(crate) use submission::TurnAdmission;
pub use submission::{RequestKey, RequestReceipt, SessionHistory, SubmissionRequest};

fn completed_termination() -> ResponseTermination {
    ResponseTermination::Completed
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct CommittedInputEntries {
    pub steering: std::ops::Range<u64>,
    pub completion: Option<u64>,
}

/// A single committed projection; catalogue and service preparation must happen
/// after releasing the store lock.
pub(crate) struct RequestBasis {
    pub turn: Option<u64>,
    pub messages: Vec<Message>,
    pub message_bytes: Vec<crate::prompt_size::MessageBytes>,
    pub previous: Option<ModelContextSnapshot>,
    pub reasoning: Reasoning,
    pub assistant_seen: bool,
    pub prefix_bound: bool,
    pub calibration: Option<RequestCalibration>,
    context_changes: Option<Vec<ModelContextChange>>,
}

/// Passive capacity-planning projection that avoids cloning message payloads.
pub(crate) struct ContextReportBasis {
    pub revision: u64,
    pub turn: Option<u64>,
    pub roles: Vec<Role>,
    pub message_bytes: Vec<crate::prompt_size::MessageBytes>,
    pub previous: Option<ModelContextSnapshot>,
    pub reasoning: Reasoning,
    pub calibration: Option<RequestCalibration>,
    context_changes: Option<Vec<ModelContextChange>>,
}

fn timeline_from_roles(
    context_changes: Option<&[ModelContextChange]>,
    roles: ion_ai::MessageRoles<'_>,
    current: &ModelContextSnapshot,
) -> Option<ModelContextTimeline> {
    let changes = context_changes?;
    let current = model_context_state(current);
    let Some((first, rest)) = changes.split_first() else {
        return Some(ModelContextTimeline {
            initial: current,
            changes: Vec::new(),
        });
    };
    let mut changes = rest.to_vec();
    // Per-result activation is durable immediately, but future exposure
    // must not split sibling results or rewrite their signed prefix.
    let mut boundary = 0;
    for change in &mut changes {
        boundary = boundary.max(change.after_message);
        while roles.get(boundary) == Some(Role::Tool) {
            boundary += 1;
        }
        change.after_message = boundary;
    }
    if changes.last().unwrap_or(first).context != current {
        changes.push(ModelContextChange {
            after_message: roles.len(),
            context: current,
        });
    }
    Some(ModelContextTimeline {
        initial: first.context.clone(),
        changes,
    })
}

impl RequestBasis {
    pub fn timeline(&self, current: &ModelContextSnapshot) -> Option<ModelContextTimeline> {
        timeline_from_roles(
            self.context_changes.as_deref(),
            ion_ai::MessageRoles::Messages(&self.messages),
            current,
        )
    }
}

impl ContextReportBasis {
    pub fn timeline(&self, current: &ModelContextSnapshot) -> Option<ModelContextTimeline> {
        timeline_from_roles(
            self.context_changes.as_deref(),
            ion_ai::MessageRoles::Roles(&self.roles),
            current,
        )
    }
}

#[derive(Deserialize)]
pub(crate) struct AssistantRecord {
    pub message: Message,
    pub tool_activities: Vec<StoredToolActivity>,
    pub execution: ModelExecution,
    #[serde(default = "Usage::unknown")]
    pub usage: Usage,
}

impl AssistantRecord {
    fn into_entry(
        self,
        turn: u64,
        termination: ResponseTermination,
    ) -> Result<SessionEntry, SessionError> {
        validate_tool_activities(&self.message, &self.tool_activities)?;
        Ok(SessionEntry::Assistant {
            turn,
            message: self.message,
            tool_activities: self.tool_activities,
            execution: self.execution,
            usage: self.usage,
            termination,
        })
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct CommittedAssistant {
    pub entry: u64,
    pub end: Option<u64>,
}

#[derive(Serialize)]
pub(crate) struct TurnClosure {
    pub entry: u64,
    pub settlements: Vec<(crate::ToolSettlement, ToolActivity)>,
}

impl SessionView {
    /// Conversation display, including user commands kept out of model context.
    pub fn display_messages(&self) -> Vec<Message> {
        selected_messages(&self.entries, &self.context_path, MessageAudience::Display)
    }

    /// Missing settlement is passively projected as unknown, never repaired here.
    pub fn user_shell_outcome(&self, admission_entry: u64) -> &UserShellOutcome {
        shell_result_at(&self.entries, admission_entry).0
    }

    pub fn turns(&self) -> Vec<TurnSummary> {
        let mut turns: Vec<TurnSummary> = Vec::new();
        let mut reasoning = Reasoning::ProviderDefault;
        let mut reasoning_at = vec![reasoning];
        for entry in &self.entries {
            match entry {
                SessionEntry::ContextSelected { head_entry } => {
                    reasoning = reasoning_at[*head_entry as usize]
                }
                SessionEntry::ReasoningSelected {
                    reasoning: selected,
                } => reasoning = *selected,
                SessionEntry::TurnStarted {
                    turn, input, model, ..
                } => turns.push(TurnSummary {
                    turn: *turn,
                    reasoning,
                    input: input.clone(),
                    model: model.clone(),
                    end: None,
                }),
                SessionEntry::TurnEnded { turn, reason } => {
                    if let Some(last) = turns.last_mut()
                        && last.turn == *turn
                    {
                        last.end = Some(reason.clone());
                    }
                }
                _ => {}
            }
            reasoning_at.push(reasoning);
        }
        turns
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CompactionRetention {
    RecentBytes(usize),
    /// Make optional room for output without summarizing the current tool batch.
    ReserveOutput(usize),
    /// The provider refused the already compacted context. Summarize any
    /// remaining settled prefix without folding the latest active tool batch.
    LatestActiveBatch,
}

pub(crate) enum CompactionPlanning {
    NothingToCompact,
    CannotFitBounds,
    Plan(CompactionPlan),
}

pub(crate) struct CompactionPlan {
    pub through_entry: u64,
    pub messages: Vec<Message>,
    pub chunked: bool,
    pub smaller_through_entry: Option<u64>,
    pub retained_input_bytes: usize,
}

#[derive(Clone)]
struct PendingTool {
    occurrence: crate::ToolOccurrence,
    call_id: String,
    name: String,
    activity: ToolActivity,
    next_child: usize,
    children: BTreeSet<usize>,
    delegations: delegation::PendingDelegations,
}

#[derive(Clone)]
struct PendingShell {
    admission_entry: u64,
    command: String,
    exclude_from_context: bool,
}

#[derive(Default, Clone)]
struct State {
    active: Option<u64>,
    active_inputs: Vec<u64>,
    // Snapshot at compaction, not Turn end: changing pins must not silently
    // rewrite the prefix of a retained provider continuation.
    compaction_inputs: Vec<u64>,
    pending_shell: Option<PendingShell>,
    assistant_seen_in_turn: bool,
    // A committed steer is assigned to the next response, including across
    // request retries, compaction, and a durable resume before that response.
    steering_waits_for_response: bool,
    prefix_bound_in_turn: bool,
    recovery: Option<RecoveryBinding>,
    pending: Vec<PendingTool>,
    backgrounds: BTreeMap<uuid::Uuid, delegation::DelegationLink>,
    last_id: u64,
    last_end: Option<(u64, TurnEndReason)>,
    last_model: Option<ModelRef>,
    tool_selection: Option<Arc<ToolSelection>>,
    reasoning: Reasoning,
    last_effective_model: Option<ModelRef>,
    last_context: Option<ModelContextSnapshot>,
    // Derived from effective-model transitions/rebases; older opaque replay stays
    // in raw history and is never revived by switching a route back.
    replay_epoch_start: u64,
    sequence: u64,
    compaction: Option<(u64, String)>,
    last_execution: Option<ModelExecution>,
    last_usage: Option<Usage>,
}

#[derive(Default)]
struct EntryTransition {
    settled: bool,
    closed_shell: Option<PendingShell>,
    resolved_tool: Option<crate::ToolOccurrence>,
}

impl State {
    fn unfinished(&self) -> Option<UnfinishedWork> {
        if let Some(turn) = self.active {
            Some(UnfinishedWork::Turn {
                turn,
                pending_tools: std::num::NonZeroUsize::new(self.pending.len()).map(|count| {
                    PendingToolEvidence {
                        count,
                        first: self.pending[0].occurrence,
                    }
                }),
            })
        } else {
            self.pending_shell
                .as_ref()
                .map(|shell| UnfinishedWork::Shell {
                    admission_entry: shell.admission_entry,
                })
        }
    }

    fn select_model(&mut self, model: &ModelRef) {
        self.last_model = Some(model.clone());
    }

    fn select_effective_model(&mut self, model: &ModelRef) {
        if self
            .last_effective_model
            .as_ref()
            .is_some_and(|prior| prior != model)
        {
            self.replay_epoch_start = self.sequence + 1;
        }
        self.last_effective_model = Some(model.clone());
    }

    fn apply(
        &mut self,
        entry: &SessionEntry,
        is_settled: &impl Fn(u64) -> bool,
    ) -> Result<EntryTransition, SessionError> {
        let mut transition = EntryTransition::default();
        match entry {
            SessionEntry::ToolSelection { selection } => {
                if self.sequence != 0 || !selection.is_filtered() {
                    return Err(SessionError::InvalidHistory);
                }
                self.tool_selection = Some(Arc::new(selection.clone()));
            }
            SessionEntry::ContextSelected { .. } => {
                if self.active.is_some() || self.pending_shell.is_some() || !self.pending.is_empty()
                {
                    return Err(SessionError::InvalidHistory);
                }
            }
            // Selection owns only future-request preferences. The operation gate
            // excludes live execution; unfinished history can await recovery.
            SessionEntry::ReasoningSelected { reasoning } => {
                reasoning
                    .validate()
                    .map_err(|_| SessionError::InvalidHistory)?;
            }
            SessionEntry::ModelSelected { .. } => {}
            SessionEntry::EffectiveModelChanged { turn, model } => {
                if self.active != Some(*turn)
                    || !self.pending.is_empty()
                    || self.last_effective_model.as_ref() == Some(model)
                {
                    return Err(SessionError::InvalidHistory);
                }
            }
            SessionEntry::ProviderReplayRebased { turn } => {
                if self.active != Some(*turn)
                    || self.assistant_seen_in_turn
                    || !self.pending.is_empty()
                {
                    return Err(SessionError::InvalidHistory);
                }
            }
            SessionEntry::ModelContextChanged { turn, context } => {
                // Discovery commits future exposure with its result, even while
                // siblings remain bound to the frozen issuing request catalog.
                // Request admission still requires every sibling to be settled.
                if self.active != Some(*turn)
                    || self.last_context.as_ref() == Some(context)
                    || !valid_model_context(context)
                {
                    return Err(SessionError::InvalidHistory);
                }
            }
            SessionEntry::UserShellAdmitted {
                command,
                exclude_from_context,
            } => {
                if self.active.is_some()
                    || self.pending_shell.is_some()
                    || command.trim().is_empty()
                    || command.contains('\0')
                {
                    return Err(SessionError::InvalidHistory);
                }
                self.pending_shell = Some(PendingShell {
                    admission_entry: self.sequence + 1,
                    command: command.clone(),
                    exclude_from_context: *exclude_from_context,
                });
            }
            SessionEntry::UserShellSettled {
                admission_entry,
                outcome,
                model_text,
            } => {
                let shell = self
                    .pending_shell
                    .as_ref()
                    .ok_or(SessionError::InvalidHistory)?;
                if self.active.is_some()
                    || shell.admission_entry != *admission_entry
                    || (model_text.is_some()
                        && (shell.exclude_from_context
                            || matches!(outcome, UserShellOutcome::Unknown)))
                {
                    return Err(SessionError::InvalidHistory);
                }
                transition.closed_shell = self.pending_shell.take();
                transition.settled = true;
            }
            SessionEntry::UncommittedUsage { .. } => {}
            SessionEntry::CacheWarm {
                turn, execution, ..
            } => {
                if self.active != Some(*turn)
                    || self.last_model.as_ref() != Some(&execution.route.logical)
                    || self.last_effective_model.as_ref() != Some(&execution.route.effective)
                {
                    return Err(SessionError::InvalidHistory);
                }
            }
            SessionEntry::Compacted {
                through_entry,
                summary,
                retained_inputs,
                ..
            } => {
                if !retained_inputs.windows(2).all(|pair| pair[0] < pair[1])
                    || retained_inputs.iter().any(|entry| {
                        entry > through_entry || self.active_inputs.binary_search(entry).is_err()
                    })
                    || !self.pending.is_empty()
                    || self.pending_shell.is_some()
                    || summary.trim().is_empty()
                    || !is_settled(*through_entry)
                    || self
                        .compaction
                        .as_ref()
                        .is_some_and(|(previous, _)| through_entry <= previous)
                {
                    return Err(SessionError::InvalidHistory);
                }
            }
            SessionEntry::TurnResumed { turn, checkpoint } => {
                if self.active != Some(*turn)
                    || self.recovery.is_none()
                    || *checkpoint != self.sequence
                {
                    return Err(SessionError::InvalidHistory);
                }
            }
            SessionEntry::TurnStarted {
                turn,
                input,
                recovery,
                completion,
                ..
            } => {
                if (!completion.is_empty()
                    && *input != crate::completion::notice_message(completion))
                    || self.active.is_some()
                    || self.pending_shell.is_some()
                    || *turn != self.last_id.saturating_add(1)
                    || !valid_user_message(input)
                {
                    return Err(SessionError::InvalidHistory);
                }
                self.active = Some(*turn);
                self.assistant_seen_in_turn = false;
                self.steering_waits_for_response = false;
                self.prefix_bound_in_turn = false;
                self.recovery = recovery.clone();
                self.last_id = *turn;
            }
            SessionEntry::Completion { turn, notices } => {
                if self.active != Some(*turn) || !self.pending.is_empty() || notices.is_empty() {
                    return Err(SessionError::InvalidHistory);
                }
            }
            SessionEntry::Steering { turn, input } => {
                if self.active != Some(*turn)
                    || !self.pending.is_empty()
                    || !valid_user_message(input)
                {
                    return Err(SessionError::InvalidHistory);
                }
                self.steering_waits_for_response = true;
            }
            SessionEntry::Assistant {
                turn,
                message,
                tool_activities,
                execution,
                termination,
                ..
            } => {
                if self.active != Some(*turn)
                    || !self.pending.is_empty()
                    || message.role != Role::Assistant
                    || self.last_model.as_ref() != Some(&execution.route.logical)
                    || self
                        .last_effective_model
                        .as_ref()
                        .is_some_and(|model| model != &execution.route.effective)
                {
                    return Err(SessionError::InvalidHistory);
                }
                if let ResponseTermination::Incomplete(reason) = termination {
                    let has_calls = message
                        .content
                        .iter()
                        .any(|part| matches!(part, Content::ToolCall(_)));
                    let text_only = message.provider_replay.is_none()
                        && message
                            .content
                            .iter()
                            .all(|part| matches!(part, Content::Text(_)))
                        && message.content.iter().any(
                            |part| matches!(part, Content::Text(text) if !text.trim().is_empty()),
                        );
                    if *reason != IncompleteReason::MaxOutputTokens || !(has_calls || text_only) {
                        return Err(SessionError::InvalidHistory);
                    }
                }
                let mut activity_index = 0usize;
                let mut call_ids = BTreeSet::new();
                for part in &message.content {
                    match part {
                        Content::ToolCall(ToolCall { id, name, .. })
                            if !id.is_empty() && !name.is_empty() =>
                        {
                            if !call_ids.insert(id.as_str()) {
                                return Err(SessionError::InvalidHistory);
                            }
                            let Some(stored) = tool_activities.get(activity_index) else {
                                return Err(SessionError::InvalidHistory);
                            };
                            if stored.call_id != *id {
                                return Err(SessionError::InvalidHistory);
                            }
                            self.pending.push(PendingTool {
                                occurrence: crate::ToolOccurrence {
                                    assistant_entry: self.sequence + 1,
                                    ordinal: activity_index,
                                },
                                call_id: id.clone(),
                                name: name.clone(),
                                activity: stored.activity.clone(),
                                next_child: 0,
                                children: BTreeSet::new(),
                                delegations: delegation::PendingDelegations::default(),
                            });
                            activity_index += 1;
                        }
                        Content::Text(_) | Content::Thinking(_) => {}
                        _ => return Err(SessionError::InvalidHistory),
                    }
                }
                if activity_index != tool_activities.len() {
                    return Err(SessionError::InvalidHistory);
                }
                self.assistant_seen_in_turn = true;
                self.steering_waits_for_response = false;
                self.prefix_bound_in_turn |= message
                    .provider_replay
                    .as_ref()
                    .is_some_and(|replay| replay.prefix_bound);
                transition.settled = self.pending.is_empty();
            }
            SessionEntry::ToolResult { turn, result } => {
                let position = self.pending.iter().position(|pending| {
                    pending.call_id == result.call_id
                        && pending.name == result.name
                        && pending.children.is_empty()
                        && pending.delegations.empty()
                });
                if self.active != Some(*turn) || position.is_none() {
                    return Err(SessionError::InvalidHistory);
                }
                let position = position.expect("checked above");
                if matches!(result.outcome, crate::ToolOutcome::NotDispatched { .. })
                    && (self.pending[position].next_child != 0
                        || self.pending[position].delegations.ever_admitted())
                {
                    return Err(SessionError::InvalidHistory);
                }
                transition.resolved_tool = Some(self.pending.remove(position).occurrence);
                transition.settled = self.pending.is_empty();
            }
            SessionEntry::ChildToolAdmitted { turn, intent } => {
                let parent = self
                    .pending
                    .iter_mut()
                    .find(|pending| pending.occurrence == intent.parent)
                    .ok_or(SessionError::InvalidHistory)?;
                if self.active != Some(*turn)
                    || intent.child != parent.next_child
                    || intent.call.name.is_empty()
                    || intent.call.name != intent.definition.name
                    || intent.call.id.is_empty()
                    || !intent.call.arguments.is_object()
                    || intent.call.raw_arguments.is_some()
                {
                    return Err(SessionError::InvalidHistory);
                }
                parent.next_child = parent
                    .next_child
                    .checked_add(1)
                    .ok_or(SessionError::InvalidHistory)?;
                parent.children.insert(intent.child);
            }
            SessionEntry::ChildToolResult {
                turn,
                parent,
                child,
                ..
            } => {
                let pending = self
                    .pending
                    .iter_mut()
                    .find(|pending| pending.occurrence == *parent)
                    .ok_or(SessionError::InvalidHistory)?;
                if self.active != Some(*turn)
                    || pending.delegations.unresolved(Some(*child))
                    || !pending.children.remove(child)
                {
                    return Err(SessionError::InvalidHistory);
                }
            }
            SessionEntry::DelegationAdmitted { .. }
            | SessionEntry::DelegationTransferred { .. }
            | SessionEntry::DelegationSettled { .. }
            | SessionEntry::ChildSessionOf { .. } => self.apply_delegation(entry)?,
            SessionEntry::TurnEnded { turn, reason } => {
                if self.active != Some(*turn) || !self.pending.is_empty() {
                    return Err(SessionError::InvalidHistory);
                }
                self.active = None;
                self.recovery = None;
                self.assistant_seen_in_turn = false;
                self.steering_waits_for_response = false;
                self.prefix_bound_in_turn = false;
                self.last_end = Some((*turn, reason.clone()));
                transition.settled = true;
            }
        }
        self.apply_context(entry);
        self.sequence += 1;
        Ok(transition)
    }
}

/// Passive, bounded input labels and preferences, not a raw-history export.
struct HistoryProjection {
    turns: usize,
    first_input: Option<SessionInputPreview>,
    latest_prompt: Option<String>,
    state: State,
    settled: BTreeSet<u64>,
    messages: Vec<ProjectedMessage>,
    #[cfg_attr(
        not(any(
            unix,
            test,
            all(
                target_arch = "wasm32",
                target_os = "unknown",
                feature = "cloudflare-journal"
            )
        )),
        expect(dead_code, reason = "consumed by the live journal")
    )]
    context_changes: Vec<ModelContextChange>,
    #[cfg_attr(
        not(any(
            unix,
            test,
            all(
                target_arch = "wasm32",
                target_os = "unknown",
                feature = "cloudflare-journal"
            )
        )),
        expect(dead_code, reason = "consumed by the live journal")
    )]
    child_records: ChildRecordIndex,
    context_index: ContextIndex,
    #[cfg(all(
        target_arch = "wasm32",
        target_os = "unknown",
        feature = "cloudflare-journal"
    ))]
    keys: projection::JournalKeys,
}

/// A live Session retains exclusive execution through effects, journal commit
/// and actual task joining. A file-backed Session also holds its writer lease.
pub struct Session {
    journal: Option<OwnedJournal>,
    header: Header,
    // Immutable after the initial entry, so catalog reads never take the store lock.
    tool_selection: Option<Arc<ToolSelection>>,
    pub(crate) operations: Arc<OperationOwner>,
    storage: Arc<storage::StorageWork>,
}

// Native copy inputs: immediate user copies have a pinned source; a managed
// child may materialize later from the original parent affinity.
#[cfg_attr(
    not(unix),
    expect(dead_code, reason = "native copy paths consume these fields")
)]
enum ArtifactSource<'a> {
    Pinned(&'a Connection),
    Saved {
        path: &'a Path,
        provider_session: uuid::Uuid,
    },
}

struct OwnedJournal {
    // Rust drops fields in order: close SQLite before releasing the file lease.
    store: Mutex<Store>,
    file: Option<FileBinding>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.storage
            .retirement
            .release(self.journal.take().expect("live journal"));
        self.storage.retirement.start(&self.storage);
    }
}

impl Session {
    fn journal(&self) -> &OwnedJournal {
        self.journal.as_ref().expect("live journal")
    }

    fn store(&self) -> &Mutex<Store> {
        &self.journal().store
    }

    fn lock_store(&self) -> Result<MutexGuard<'_, Store>, SessionError> {
        let store = self.store().lock().map_err(|_| SessionError::Poisoned)?;
        store.ensure_healthy()?;
        Ok(store)
    }

    pub fn create(path: impl AsRef<Path>, cwd: Option<&Path>) -> Result<Self, SessionError> {
        Self::create_with_tool_selection(path, cwd, ToolSelection::all())
    }

    /// Set a model-tool restriction for this Session without granting tools.
    /// Unrestricted creation needs no metadata entry.
    pub fn create_with_tool_selection(
        path: impl AsRef<Path>,
        cwd: Option<&Path>,
        selection: ToolSelection,
    ) -> Result<Self, SessionError> {
        let entries = Self::initial_entries(selection, None);
        Self::create_initial(path.as_ref(), cwd, uuid::Uuid::new_v4(), &entries, None)
    }

    /// Create a Session with its already validated model and reasoning. The
    /// preferences and tool restriction commit with the native Session header.
    pub fn create_bound(
        path: impl AsRef<Path>,
        cwd: Option<&Path>,
        selection: ToolSelection,
        model: ModelRef,
        reasoning: Reasoning,
    ) -> Result<Self, SessionError> {
        let entries = Self::initial_entries(selection, Some((model, reasoning)));
        Self::create_initial(path.as_ref(), cwd, uuid::Uuid::new_v4(), &entries, None)
    }

    /// Create a native Session whose journal lives only in this process. An
    /// explicit `cwd` must be an existing directory and is canonicalized; `None`
    /// leaves the workspace unspecified. Receipts and recovery checkpoints
    /// are only available while the Session is retained, including through
    /// read-only lanes after shutdown. This does not restrict tool effects.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn in_memory(cwd: Option<&Path>) -> Result<Self, SessionError> {
        Self::in_memory_initial(cwd, &[], Executor::default())
    }

    /// Create an in-memory Session with the same initial model, reasoning and
    /// tool restriction as [`Self::create_bound`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn in_memory_bound(
        cwd: Option<&Path>,
        selection: ToolSelection,
        model: ModelRef,
        reasoning: Reasoning,
    ) -> Result<Self, SessionError> {
        let entries = Self::initial_entries(selection, Some((model, reasoning)));
        Self::in_memory_initial(cwd, &entries, Executor::default())
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    fn in_memory_initial(
        cwd: Option<&Path>,
        entries: &[SessionEntry],
        executor: Executor,
    ) -> Result<Self, SessionError> {
        let seed = store::StoreSeed::prepare(entries)?;
        let mut header = Header::new(uuid::Uuid::new_v4(), cwd)?;
        let store = seed.initialize_in_memory(&mut header, |_| Ok(()))?;
        Ok(Self::from_store(store, header, None, executor))
    }

    fn initial_entries(
        selection: ToolSelection,
        binding: Option<(ModelRef, Reasoning)>,
    ) -> Vec<SessionEntry> {
        let mut entries = Vec::new();
        if selection.is_filtered() {
            entries.push(SessionEntry::ToolSelection { selection });
        }
        if let Some((model, reasoning)) = binding {
            entries.push(SessionEntry::ModelSelected { model });
            if reasoning != Reasoning::default() {
                entries.push(SessionEntry::ReasoningSelected { reasoning });
            }
        }
        entries
    }

    pub fn tool_selection(&self) -> Option<&ToolSelection> {
        self.tool_selection.as_deref()
    }

    #[cfg(unix)]
    fn create_initial(
        path: &Path,
        cwd: Option<&Path>,
        id: uuid::Uuid,
        entries: &[SessionEntry],
        artifact_source: Option<ArtifactSource<'_>>,
    ) -> Result<Self, SessionError> {
        let opened = OpenedStore::create(path, cwd, id, entries, artifact_source)?;
        Ok(Self::from_native(opened, Executor::default()))
    }

    #[cfg(not(unix))]
    fn create_initial(
        _: &Path,
        _: Option<&Path>,
        _: uuid::Uuid,
        _: &[SessionEntry],
        _: Option<ArtifactSource<'_>>,
    ) -> Result<Self, SessionError> {
        Err(SessionError::FilePlatformUnsupported)
    }

    #[cfg(unix)]
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SessionError> {
        let opened = OpenedStore::open(path.as_ref(), |cut| {
            cut.project(ProjectionMode::Working, |_| {})
        })?;
        Ok(Self::from_native(opened, Executor::default()))
    }

    #[cfg(not(unix))]
    pub fn open(_: impl AsRef<Path>) -> Result<Self, SessionError> {
        Err(SessionError::FilePlatformUnsupported)
    }

    #[cfg(unix)]
    fn from_native(opened: OpenedStore, executor: Executor) -> Self {
        Self::from_store(opened.store, opened.header, Some(opened.file), executor)
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    fn from_store(
        store: Store,
        header: Header,
        file: Option<FileBinding>,
        executor: Executor,
    ) -> Self {
        Self {
            tool_selection: store.working.state.tool_selection.clone(),
            journal: Some(OwnedJournal {
                store: Mutex::new(store),
                file,
            }),
            header,
            operations: Arc::new(OperationOwner::new(executor.clone())),
            storage: Arc::new(storage::StorageWork::new(executor)),
        }
    }

    /// Copy committed conversation and context into a new Session. Future
    /// entries are independent; the working directory remains shared.
    pub fn clone_to(&self, path: impl AsRef<Path>) -> Result<Self, SessionError> {
        self.copy_at(path.as_ref(), self.cwd(), None)
    }

    /// Copy a saved Session's committed history and referenced artifacts into
    /// a new Session bound to `cwd`. Leave the source binding unchanged.
    /// This does not open a runtime or copy any workspace authority.
    pub fn clone_into_workspace(
        &self,
        path: impl AsRef<Path>,
        cwd: &Path,
    ) -> Result<Self, SessionError> {
        self.copy_at(path.as_ref(), Some(cwd), None)
    }

    /// Copy the valid prefix at a selected Turn boundary into an independent
    /// Session. The source and target still share the live working directory.
    pub fn fork_to(&self, path: impl AsRef<Path>, point: ForkPoint) -> Result<Self, SessionError> {
        self.copy_at(path.as_ref(), self.cwd(), Some(point))
    }

    /// Copy an in-memory Session without creating a saved database. A selected
    /// boundary limits the prefix and its referenced artifacts, like a fork.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn copy_in_memory(&self, point: Option<ForkPoint>) -> Result<Self, SessionError> {
        if self.is_persisted() {
            return Err(SessionError::MemorySessionRequired);
        }
        let store = self.lock_store()?;
        let revision = store.working.state.sequence;
        let boundary = point
            .map(|point| ForkBoundary::locate(&store.working.context_index, point))
            .transpose()?;
        let entries = copy_entries(&store.connection, revision, boundary.as_ref())?;
        let seed = store::StoreSeed::prepare(&entries)?;
        let mut header = Header::new(uuid::Uuid::new_v4(), self.cwd())?;
        let destination = seed.initialize_in_memory(&mut header, |tx| {
            artifacts::copy(&store.connection, tx, &entries)
        })?;
        Ok(Self::from_store(
            destination,
            header,
            None,
            Executor::default(),
        ))
    }

    fn copy_at(
        &self,
        path: &Path,
        cwd: Option<&Path>,
        point: Option<ForkPoint>,
    ) -> Result<Self, SessionError> {
        let connection = self.open_file_reader()?;
        self.pin_copy(&connection, point)?.materialize(path, cwd)
    }

    fn pin_copy<'a>(
        &self,
        connection: &'a Connection,
        point: Option<ForkPoint>,
    ) -> Result<CopyCut<'a>, SessionError> {
        let store = self.lock_store()?;
        let revision = store.working.state.sequence;
        let boundary = point
            .map(|point| ForkBoundary::locate(&store.working.context_index, point))
            .transpose()?;
        let snapshot = connection.unchecked_transaction()?;
        self.check_read_snapshot(&snapshot, revision)?;
        Ok(CopyCut {
            snapshot,
            revision,
            boundary,
        })
    }

    /// Preferences of the exact prefix a fork will copy, not merely those at
    /// Turn admission. Idle recovery/preferences can change before a Turn ends.
    pub fn fork_preferences(
        &self,
        point: ForkPoint,
    ) -> Result<(ModelRef, Reasoning), SessionError> {
        let source = self.lock_store()?;
        let index = &source.working.context_index;
        let boundary = ForkBoundary::locate(index, point)?;
        let (entry, reasoning) = index.preferences_at(boundary.head);
        let model = match boundary.before_model(&source.connection)? {
            Some(model) => model,
            None if entry != 0 => match read_entry(&source.connection, entry)? {
                SessionEntry::TurnStarted { model, .. } | SessionEntry::ModelSelected { model } => {
                    model
                }
                _ => return Err(SessionError::InvalidHistory),
            },
            None => return Err(SessionError::InvalidForkPoint),
        };
        Ok((model, reasoning))
    }

    /// Read only the immutable logical identity, not execution status or history
    /// validity. Catalog lookup can filter headers before validating full history.
    pub fn inspect_id(path: impl AsRef<Path>) -> Result<uuid::Uuid, SessionError> {
        Ok(Self::inspect_location(path)?.id)
    }

    /// Read the saved location and advisory activity without replaying history
    /// or acquiring a writer lease. This does not authorize execution.
    pub fn inspect_location(path: impl AsRef<Path>) -> Result<SessionLocation, SessionError> {
        let path = database_path(path.as_ref())?;
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure_connection(&connection)?;
        let header = read_header(&connection)?;
        Ok(SessionLocation {
            id: header.id,
            cwd: header.cwd,
            activity_at: header.activity_at,
        })
    }

    /// Validate committed history without accumulating historical payloads. Labels
    /// contain at most 120 characters from the first input's first line.
    pub fn inspect_metadata(path: impl AsRef<Path>) -> Result<SessionMetadata, SessionError> {
        Self::inspect_report(path.as_ref(), |_| {}, None)
    }

    /// Validate metadata until cancellation, checking before each stored record.
    /// Does not interrupt an in-progress SQLite read or record decode.
    pub fn inspect_metadata_until(
        path: impl AsRef<Path>,
        stop: &CancellationToken,
    ) -> Result<SessionMetadata, SessionError> {
        Self::inspect_report(path.as_ref(), |_| {}, Some(stop))
    }

    /// Visit committed conversation text during one read-only validation pass.
    /// Only plain text from accepted prompts, steering and assistant messages
    /// is visited. The callback must only project data: the journal may still
    /// fail validation or be cancelled before this function returns.
    pub fn inspect_conversation_until(
        path: impl AsRef<Path>,
        mut visit_text: impl FnMut(&str),
        stop: &CancellationToken,
    ) -> Result<SessionMetadata, SessionError> {
        Self::inspect_report(
            path.as_ref(),
            |entry| {
                let message = match entry {
                    SessionEntry::TurnStarted { input, .. }
                    | SessionEntry::Steering { input, .. }
                    | SessionEntry::Assistant { message: input, .. } => input,
                    _ => return,
                };
                for part in &message.content {
                    if let Content::Text(text) = part {
                        visit_text(text);
                    }
                }
            },
            Some(stop),
        )
    }

    /// Validate one saved cut and account for all recorded routes and purposes
    /// without acquiring write ownership or retaining the raw history.
    pub fn inspect_usage(
        path: impl AsRef<Path>,
    ) -> Result<(SessionMetadata, crate::SessionUsage), SessionError> {
        let mut usage = crate::session_usage::UsageIndex::default();
        let metadata = Self::inspect_report(path.as_ref(), |entry| usage.observe(&entry), None)?;
        Ok((metadata, usage.report()))
    }

    /// Validate one saved cut and return caller-projected Turn inputs with
    /// their closure status. The mapper must only project data: it runs while
    /// the snapshot is open and before the entire journal has been validated.
    pub fn inspect_turns<T>(
        path: impl AsRef<Path>,
        mut project_input: impl FnMut(&Message) -> T,
    ) -> Result<(SessionMetadata, Vec<TurnListing<T>>), SessionError> {
        let mut turns = Vec::<TurnListing<T>>::new();
        let metadata = Self::inspect_report(
            path.as_ref(),
            |entry| match entry {
                SessionEntry::TurnStarted { turn, input, .. } => turns.push(TurnListing {
                    turn,
                    input: project_input(&input),
                    ended: false,
                }),
                SessionEntry::TurnEnded { turn, .. } => {
                    let last = turns.last_mut().expect("validated admission");
                    debug_assert_eq!(last.turn, turn);
                    last.ended = true;
                }
                _ => {}
            },
            None,
        )?;
        Ok((metadata, turns))
    }

    fn inspect_report(
        path: &Path,
        observe: impl FnMut(SessionEntry),
        stop: Option<&CancellationToken>,
    ) -> Result<SessionMetadata, SessionError> {
        store::check_inspection_stop(stop)?;
        let path = database_path(path)?;
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure_connection(&connection)?;
        let checkpoint = ReadCheckpoint::pin(&connection)?;
        let projection = checkpoint.project_until(ProjectionMode::Metadata, observe, stop)?;
        let header = checkpoint.header;
        Ok(SessionMetadata {
            id: header.id,
            cwd: header.cwd,
            name: header.name,
            last_model: projection.state.last_model,
            turns: projection.turns,
            first_input: projection.first_input,
            latest_prompt: projection.latest_prompt,
            activity_at: header.activity_at,
        })
    }

    /// Read persisted facts without taking write ownership or repairing history.
    pub fn inspect(path: impl AsRef<Path>) -> Result<SessionView, SessionError> {
        let path = database_path(path.as_ref())?;
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure_connection(&connection)?;
        let mut entries = Vec::new();
        let (header, projection) = {
            let checkpoint = ReadCheckpoint::pin(&connection)?;
            let projection =
                checkpoint.project(ProjectionMode::Metadata, |entry| entries.push(entry))?;
            (checkpoint.header, projection)
        };
        let HistoryProjection {
            state,
            context_index,
            ..
        } = projection;
        let context_path = context_index.path(context_index.head());
        let messages = selected_messages(&entries, &context_path, MessageAudience::Model);
        Ok(SessionView {
            id: header.id,
            cwd: header.cwd,
            name: header.name,
            context_path,
            entries,
            messages,
            unfinished: state.unfinished(),
            last_end: state.last_end,
            last_model: state.last_model,
            reasoning: state.reasoning,
            last_effective_model: state.last_effective_model,
            last_context: state.last_context,
            compacted_through: state.compaction.map(|(through, _)| through),
            last_execution: state.last_execution,
            last_usage: state.last_usage,
        })
    }

    /// Logical execution identity; independent of path and provider affinity.
    pub fn id(&self) -> uuid::Uuid {
        self.header.id
    }

    /// Whether this Session is backed by a file journal.
    pub fn is_persisted(&self) -> bool {
        self.journal().file.is_some()
    }

    /// Location of the native journal, for operations that require a file.
    pub fn file_path(&self) -> Result<&Path, SessionError> {
        self.journal()
            .file
            .as_ref()
            .map(FileBinding::path)
            .ok_or(SessionError::FileLocationRequired)
    }
    pub fn cwd(&self) -> Option<&Path> {
        self.header.cwd.as_deref()
    }
    /// Stable transport affinity identity. Conversation copies get a fresh ID
    /// through `create`, while reopening reads the existing immutable header.
    pub fn provider_session_id(&self) -> uuid::Uuid {
        self.header.provider_session_id
    }
    /// Run one admitted direct shell through retained, Session-owned custody.
    /// The host must preflight its executor before calling this entry point.
    /// Its owned callback respects stop before new effects and joins all work
    /// already started before returning the observed output.
    pub fn run_user_shell<F, W, O>(
        self: &Arc<Self>,
        command: String,
        exclude_from_context: bool,
        stop: CancellationToken,
        execute: F,
    ) -> Operation<crate::ToolOutput, SessionError>
    where
        F: FnOnce(String, CancellationToken, ArtifactSink) -> W + Send + 'static,
        W: std::future::Future<Output = O> + Send + 'static,
        O: Into<UserShellObservation>,
    {
        let stop = stop.child_token();
        let session = self.clone();
        self.operations.start(stop.clone(), async move {
            if stop.is_cancelled() {
                return Err(SessionError::UserShellCancelled);
            }
            let io = session.io()?;
            let admission_command = command.clone();
            let admission_stop = stop.clone();
            let entry = io
                .run(move |session| {
                    if admission_stop.is_cancelled() {
                        return Err(SessionError::UserShellCancelled);
                    }
                    session.admit_user_shell(admission_command, exclude_from_context)
                })
                .await?;
            if stop.is_cancelled() {
                return Err(SessionError::UserShellCancelled);
            }
            let UserShellObservation { output, model_text } =
                execute(command, stop, session.artifact_sink().for_shell(entry))
                    .await
                    .into();
            let model_text = model_text.filter(|_| !exclude_from_context);
            io.run(move |session| {
                session.record_user_shell(entry, output.clone(), model_text)?;
                Ok(output)
            })
            .await
        })
    }

    fn admit_user_shell(
        &self,
        command: String,
        exclude_from_context: bool,
    ) -> Result<u64, SessionError> {
        let mut store = self.lock_store()?;
        let mut entries = store.working.interrupted_operation_entries();
        entries.push(SessionEntry::UserShellAdmitted {
            command,
            exclude_from_context,
        });
        store.append(&entries)?;
        Ok(store.working.state.sequence)
    }

    fn record_user_shell(
        &self,
        admission_entry: u64,
        output: crate::ToolOutput,
        model_text: Option<crate::ToolModelText>,
    ) -> Result<(), SessionError> {
        let mut store = self.lock_store()?;
        store.append(&[SessionEntry::UserShellSettled {
            admission_entry,
            outcome: UserShellOutcome::Observed { output },
            model_text,
        }])
    }

    /// Check current idleness without reserving it for a later action.
    pub fn ensure_idle(&self) -> Result<(), SessionError> {
        self.reserve_idle().map(drop)
    }

    /// Hold reversible idle authority through synchronous binding preparation
    /// and publication. Failed preparation releases it without closing execution.
    pub fn reserve_idle(&self) -> Result<IdleSession<'_>, SessionError> {
        self.operations.try_lock().map_err(SessionError::from)
    }

    /// Fence publication of a passively prepared binding against a model
    /// change through a shared Session. This only samples in-memory state
    /// and refuses contended storage rather than blocking a client pump.
    pub fn reserve_idle_at_model(
        &self,
        expected: Option<&ModelRef>,
    ) -> Result<IdleSession<'_>, SessionError> {
        let idle = self.reserve_idle()?;
        let store = self.store().try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => SessionError::OperationActive,
            std::sync::TryLockError::Poisoned(_) => SessionError::Poisoned,
        })?;
        store.ensure_healthy()?;
        if store.working.state.last_model.as_ref() != expected {
            return Err(SessionError::StaleBindingModel);
        }
        Ok(idle)
    }

    /// Create an independent serial lane for blocking Session storage work.
    /// Shutdown closes lane admission, including on already-created lanes.
    pub fn io(self: &Arc<Self>) -> Result<SessionIo, SessionError> {
        SessionIo::new(self)
    }

    // Only a live, reserved background destination may capture this capability,
    // before durable admission or dispatch and while storage is still Open.
    // Serialized delegation coordinates cannot mint late write authority.
    pub(crate) fn transferred_io(
        self: &Arc<Self>,
        _destination: &crate::delegation::BackgroundTransfer,
    ) -> Result<SessionIo, SessionError> {
        SessionIo::new_transferred(self)
    }

    /// Create an explicit read-only storage lane. Unlike `io`, it remains
    /// available after completed shutdown, but not while shutdown joins work.
    pub fn reader(self: &Arc<Self>) -> Result<SessionReader, SessionError> {
        SessionReader::new(self)
    }

    /// Close execution admission, request stop and join retained work. A timed-out
    /// wait leaves admission closed. This also reports unread operation failures
    /// without consuming a retained handle's result. Complete shutdown before
    /// destroying the Tokio runtime; a genuine task panic cannot prove quiescence.
    /// Transferred background jobs belong to their destination's custody, not
    /// this engine. This joins the storage cut, not those jobs; their previously
    /// reserved private lanes may still record observed outcomes afterward.
    pub async fn shutdown(&self) -> Result<(), SessionError> {
        let execution = self.operations.shutdown().await.map_err(SessionError::from);
        let storage = self.storage.shutdown().await.map_err(SessionError::Storage);
        match (execution, storage) {
            (Err(execution), Err(storage)) => {
                Err(SessionError::Shutdown(format!("{execution}; {storage}")))
            }
            (Err(error), _) | (_, Err(error)) => Err(error),
            _ => Ok(()),
        }
    }

    pub fn entry_count(&self) -> Result<u64, SessionError> {
        Ok(self.lock_store()?.working.state.sequence)
    }

    /// Provider-neutral context projection when no effective target is supplied.
    /// Opaque provider replay is retained only for the direct-model case where
    /// the logical selection and last effective physical model are identical.
    /// Request preparation uses `request_basis` with the resolved effective
    /// model to capture context, reasoning and replay state together.
    pub fn context_messages(&self) -> Result<Vec<Message>, SessionError> {
        let store = self.lock_store()?;
        let direct = match (
            store.working.state.last_model.as_ref(),
            store.working.state.last_effective_model.as_ref(),
        ) {
            (Some(logical), Some(effective)) if logical == effective => Some(effective),
            _ => None,
        };
        Ok(context_projection(&store.working, direct))
    }

    pub fn model_context(&self) -> Result<Option<ModelContextSnapshot>, SessionError> {
        Ok(self.lock_store()?.working.state.last_context.clone())
    }

    pub(crate) fn request_basis(&self, model: &ModelRef) -> Result<RequestBasis, SessionError> {
        let store = self.lock_store()?;
        Self::request_basis_at(&store.working, model)
    }

    pub(crate) fn context_report_basis(
        &self,
        model: &ModelRef,
    ) -> Result<ContextReportBasis, SessionError> {
        let store = self.lock_store()?;
        Self::context_report_basis_at(&store.working, model)
    }

    pub(crate) fn usage_and_context_report_basis(
        &self,
        model: &ModelRef,
    ) -> Result<
        (
            crate::SessionUsageSnapshot,
            Result<ContextReportBasis, SessionError>,
        ),
        SessionError,
    > {
        let store = self.lock_store()?;
        let working = &store.working;
        let state = &working.state;
        let header = {
            let snapshot = store.connection.unchecked_transaction()?;
            self.check_read_snapshot(&snapshot, state.sequence)?
        };
        let usage = crate::SessionUsageSnapshot {
            revision: state.sequence,
            name: header.name,
            // Turns are numbered contiguously across all alternatives.
            turns: state.last_id,
            compacted_through: state.compaction.as_ref().map(|(through, _)| *through),
            usage: working.context_index.usage.report(),
        };
        Ok((usage, Self::context_report_basis_at(working, model)))
    }

    fn request_basis_at(
        working: &WorkingJournal,
        model: &ModelRef,
    ) -> Result<RequestBasis, SessionError> {
        let state = &working.state;
        let (messages, message_bytes) = context::request_projection(working, model)?;
        Ok(RequestBasis {
            turn: state.active,
            messages,
            message_bytes,
            previous: state.last_context.clone(),
            reasoning: state.reasoning,
            assistant_seen: state.assistant_seen_in_turn,
            prefix_bound: state.prefix_bound_in_turn,
            calibration: working.calibration.clone(),
            context_changes: (state.compaction.is_none()
                && state.replay_epoch_start == 0
                && state.last_effective_model.as_ref() == Some(model))
            .then(|| working.context_changes.clone()),
        })
    }

    fn context_report_basis_at(
        working: &WorkingJournal,
        model: &ModelRef,
    ) -> Result<ContextReportBasis, SessionError> {
        let state = &working.state;
        let (roles, message_bytes) = context::report_projection(working, model)?;
        Ok(ContextReportBasis {
            revision: state.sequence,
            turn: state.active,
            roles,
            message_bytes,
            previous: state.last_context.clone(),
            reasoning: state.reasoning,
            calibration: working.calibration.clone(),
            context_changes: (state.compaction.is_none()
                && state.replay_epoch_start == 0
                && state.last_effective_model.as_ref() == Some(model))
            .then(|| working.context_changes.clone()),
        })
    }

    /// Return a full provider-neutral context timeline only while the raw
    /// message projection is still byte-for-byte comparable to Session history.
    /// Compaction or a replay epoch change deliberately falls back to the
    /// latest leading context instead of guessing at provider prefix semantics.
    #[cfg(test)]
    pub(crate) fn context_timeline_for(
        &self,
        model: &ModelRef,
        current: &ModelContextSnapshot,
    ) -> Result<Option<ModelContextTimeline>, SessionError> {
        Ok(self.request_basis(model)?.timeline(current))
    }

    /// Project a request for one model without reviving opaque replay from a
    /// previous model epoch. The raw Session keeps every original message.
    #[cfg(test)]
    pub(crate) fn context_messages_for(
        &self,
        model: &ModelRef,
    ) -> Result<Vec<Message>, SessionError> {
        let store = self.lock_store()?;
        Ok(context_projection(&store.working, Some(model)))
    }

    // Preparing an incompatible request does not discard the current
    // calibration. Only admitted issuance advances runtime scope.
    pub(crate) fn activate_request_calibration(
        &self,
        measurement: &RequestMeasurement,
        scope: &RequestScope,
    ) -> Result<(), SessionError> {
        let mut store = self.lock_store()?;
        if store
            .working
            .calibration
            .as_ref()
            .is_some_and(|calibration| !calibration.applies(measurement, scope))
        {
            store.working.calibration = None;
        }
        Ok(())
    }

    pub(crate) fn set_request_calibration(
        &self,
        calibration: RequestCalibration,
    ) -> Result<(), SessionError> {
        let mut store = self.lock_store()?;
        store.working.calibration = Some(calibration);
        Ok(())
    }

    /// Admit one prepared coding request atomically before provider issuance.
    /// A failed write publishes neither its effective-model change nor context.
    pub(crate) fn admit_request(
        &self,
        turn: u64,
        model: ModelRef,
        context: ModelContextSnapshot,
    ) -> Result<bool, SessionError> {
        let mut store = self.lock_store()?;
        let change = store.working.plan_request(turn, model, context)?;
        store.commit_turn_change(change)
    }

    /// Permanently omit prior opaque replay from future model requests after
    /// an adapter detects a changed signed context before dispatch.
    pub(crate) fn rebase_provider_replay(&self, turn: u64) -> Result<(), SessionError> {
        let mut store = self.lock_store()?;
        store.append(&[SessionEntry::ProviderReplayRebased { turn }])
    }

    pub(crate) fn record_uncommitted_usage(
        &self,
        purpose: ModelUsagePurpose,
        execution: ModelExecution,
        usage: Usage,
    ) -> Result<(), SessionError> {
        let mut store = self.lock_store()?;
        store.append(&[SessionEntry::UncommittedUsage {
            purpose,
            execution,
            usage,
        }])
    }

    pub(crate) fn record_cache_warm(
        &self,
        turn: u64,
        execution: ModelExecution,
        usage: Usage,
    ) -> Result<(), SessionError> {
        let mut store = self.lock_store()?;
        store.append(&[SessionEntry::CacheWarm {
            turn,
            execution,
            usage,
        }])
    }

    pub(crate) fn record_compaction(
        &self,
        through_entry: u64,
        summary: String,
        execution: ModelExecution,
        usage: Usage,
    ) -> Result<(), SessionError> {
        let mut store = self.lock_store()?;
        let retained_inputs = store
            .working
            .state
            .active_inputs
            .iter()
            .copied()
            .take_while(|entry| *entry <= through_entry)
            .collect();
        store.append(&[SessionEntry::Compacted {
            through_entry,
            summary,
            retained_inputs,
            execution,
            usage,
        }])
    }
    pub fn status(&self) -> Result<SessionStatus, SessionError> {
        let store = self.lock_store()?;
        let header = read_header(&store.connection)?;
        Ok(SessionStatus {
            cwd: header.cwd,
            name: header.name,
            reasoning: store.working.state.reasoning,
            entries: store.working.state.sequence,
        })
    }

    fn check_read_snapshot(
        &self,
        snapshot: &Connection,
        expected: u64,
    ) -> Result<Header, SessionError> {
        let header = read_header(snapshot)?;
        store::check_read_frontier(snapshot, expected)?;
        if header.id != self.id() || header.provider_session_id != self.provider_session_id() {
            return Err(SessionError::InvalidHistory);
        }
        Ok(header)
    }

    fn open_file_reader(&self) -> Result<Connection, SessionError> {
        let connection =
            Connection::open_with_flags(self.file_path()?, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure_connection(&connection)?;
        Ok(connection)
    }

    // Select from the hot index and materialize from the same committed cut.
    // Only internal projections belong here: a pathless read holds the Store
    // through materialization. The file path releases it as soon as WAL is pinned.
    fn read_committed<S, T>(
        &self,
        select: impl FnOnce(&Store, &Header) -> Result<S, SessionError>,
        materialize: impl FnOnce(&Connection, S) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        if !self.is_persisted() {
            let store = self.lock_store()?;
            let header = read_header(&store.connection)?;
            let selection = select(&store, &header)?;
            return materialize(&store.connection, selection);
        }
        let connection = self.open_file_reader()?;
        let (snapshot, selection) = {
            let store = self.lock_store()?;
            let snapshot = connection.unchecked_transaction()?;
            let header = self.check_read_snapshot(&snapshot, store.working.state.sequence)?;
            let selection = select(&store, &header)?;
            (snapshot, selection)
        };
        materialize(&snapshot, selection)
    }

    pub fn view(&self) -> Result<SessionView, SessionError> {
        let (mut view, sequence) = if self.is_persisted() {
            let connection = self.open_file_reader()?;
            let (snapshot, mut view, sequence) = self.pin_view(&connection)?;
            view.entries = read_entries(&snapshot)?;
            (view, sequence)
        } else {
            // A pathless journal has no independent WAL reader. Keep the
            // connection and projection at the same cut under its owner lock.
            let store = self.lock_store()?;
            let mut view = self.view_at(&store, read_header(&store.connection)?)?;
            view.entries = read_entries(&store.connection)?;
            (view, store.working.state.sequence)
        };
        if view.entries.len() as u64 != sequence {
            return Err(SessionError::InvalidHistory);
        }
        view.messages =
            selected_messages(&view.entries, &view.context_path, MessageAudience::Model);
        Ok(view)
    }

    fn pin_view<'a>(
        &self,
        connection: &'a Connection,
    ) -> Result<(rusqlite::Transaction<'a>, SessionView, u64), SessionError> {
        let store = self.lock_store()?;
        // Pin the WAL read with the first SELECT while holding the same lock
        // that publishes writer state. Decode journal payloads only after it
        // is released; header, cursor and hot state belong to this one cut.
        let snapshot = connection.unchecked_transaction()?;
        let view = self.view_at(&store, read_header(&snapshot)?)?;
        Ok((snapshot, view, store.working.state.sequence))
    }

    fn view_at(&self, store: &Store, header: Header) -> Result<SessionView, SessionError> {
        if header.identity() != self.header.identity() {
            return Err(SessionError::InvalidHistory);
        }
        let context_path = store
            .working
            .context_index
            .path(store.working.context_index.head());
        Ok(SessionView {
            id: header.id,
            cwd: header.cwd,
            name: header.name,
            context_path,
            entries: Vec::new(),
            messages: Vec::new(),
            unfinished: store.working.state.unfinished(),
            last_end: store.working.state.last_end.clone(),
            last_model: store.working.state.last_model.clone(),
            reasoning: store.working.state.reasoning,
            last_effective_model: store.working.state.last_effective_model.clone(),
            last_context: store.working.state.last_context.clone(),
            compacted_through: store
                .working
                .state
                .compaction
                .as_ref()
                .map(|(through, _)| *through),
            last_execution: store.working.state.last_execution.clone(),
            last_usage: store.working.state.last_usage,
        })
    }

    /// Commit display metadata and return its canonical name. History remains append-only.
    pub fn set_name(&self, name: Option<&str>) -> Result<Option<String>, SessionError> {
        let name = name.map(str::trim).filter(|name| !name.is_empty());
        if name.is_some_and(|name| name.len() > 120 || name.chars().any(char::is_control)) {
            return Err(SessionError::InvalidName);
        }
        let mut store = self.lock_store()?;
        store.transaction(|tx, mut header| {
            header.name = name.map(str::to_owned);
            store::update_header(tx, &header)?;
            Ok(header.name)
        })
    }

    /// Persist an idle Session's identity without route validation. Use
    /// `Agent::select_model` to preflight the retained generation preference.
    pub fn select_model(&self, model: ModelRef) -> Result<(), SessionError> {
        let guard = self.operations.try_lock().map_err(SessionError::from)?;
        self.record_selection(&guard, model, None)
    }

    pub fn model_preference(&self) -> Result<Option<ModelRef>, SessionError> {
        Ok(self.lock_store()?.working.state.last_model.clone())
    }

    pub fn reasoning(&self) -> Result<Reasoning, SessionError> {
        Ok(self.lock_store()?.working.state.reasoning)
    }

    /// Caller holds this Session's operation gate through preflight and publication.
    /// Persist the validated pair together: an invocation-only model override must
    /// not leave a preference incompatible with the model restored on reopen.
    pub(crate) fn record_selection(
        &self,
        _guard: &IdleSession<'_>,
        model: ModelRef,
        reasoning: Option<Reasoning>,
    ) -> Result<(), SessionError> {
        let mut store = self.lock_store()?;
        let mut entries = Vec::new();
        if store.working.state.last_model.as_ref() != Some(&model) {
            entries.push(SessionEntry::ModelSelected { model });
        }
        if let Some(reasoning) = reasoning
            && store.working.state.reasoning != reasoning
        {
            entries.push(SessionEntry::ReasoningSelected { reasoning });
        }
        if entries.is_empty() {
            return Ok(());
        }
        store.append(&entries)
    }

    /// Close any interrupted Turn and accept the next input in one transaction.
    /// Caller owns this Session's operation custody for the entire resulting Turn.
    #[cfg(test)]
    pub(crate) fn begin_turn(
        &self,
        prompt: String,
        model: ModelRef,
    ) -> Result<(u64, usize), SessionError> {
        self.begin_turn_message(
            Message {
                role: Role::User,
                content: vec![Content::Text(prompt)],
                provider_replay: None,
            },
            model,
        )
    }

    #[cfg(test)]
    pub(crate) fn begin_turn_message(
        &self,
        input: Message,
        model: ModelRef,
    ) -> Result<(u64, usize), SessionError> {
        match self.admit_turn(input, model, None, None)? {
            TurnAdmission::New {
                turn, interrupted, ..
            } => Ok((turn, interrupted)),
            TurnAdmission::Existing(_) => unreachable!("anonymous input cannot reconcile"),
        }
    }

    pub(crate) fn selected_context_path(&self) -> Result<Vec<u64>, SessionError> {
        let store = self.lock_store()?;
        Ok(store
            .working
            .context_index
            .path(store.working.context_index.head()))
    }

    pub(crate) fn admit_turn(
        &self,
        input: Message,
        model: ModelRef,
        request: Option<RequestKey>,
        recovery: Option<RecoveryBinding>,
    ) -> Result<TurnAdmission, SessionError> {
        self.admit_turn_input(input, model, request, recovery, Vec::new())
    }

    pub(crate) fn admit_turn_input(
        &self,
        input: Message,
        model: ModelRef,
        request: Option<RequestKey>,
        recovery: Option<RecoveryBinding>,
        completion: Vec<crate::CompletionNotice>,
    ) -> Result<TurnAdmission, SessionError> {
        let mut store = self.lock_store()?;
        let plan = store.working.plan_admission(
            input,
            model,
            request,
            recovery,
            completion,
            |key, input| {
                submission::request_receipt(&store.connection, self.id(), key, Some(input))
            },
        )?;
        match plan {
            turn_write::AdmissionPlan::Existing(receipt) => Ok(TurnAdmission::Existing(receipt)),
            turn_write::AdmissionPlan::Write(change) => store.commit_turn_change(change),
        }
    }

    #[cfg(test)]
    pub(crate) fn record_assistant(
        &self,
        turn: u64,
        message: Message,
        usage: Usage,
        continue_turn: bool,
    ) -> Result<bool, SessionError> {
        let activities = default_tool_activities(&message);
        let logical = self
            .lock_store()?
            .working
            .state
            .last_model
            .clone()
            .ok_or(SessionError::InvalidHistory)?;
        let effective = logical.clone();
        {
            let mut store = self.lock_store()?;
            if store
                .working
                .state
                .last_effective_model
                .as_ref()
                .is_some_and(|previous| previous != &effective)
            {
                store.append(&[SessionEntry::EffectiveModelChanged {
                    turn,
                    model: effective.clone(),
                }])?;
            }
        }
        let assistant = AssistantRecord {
            message,
            tool_activities: activities,
            execution: ModelExecution {
                route: ion_ai::ModelRoute {
                    logical,
                    effective,
                    reason: ion_ai::ModelRouteReason::UserRequest,
                },
                returned_model: None,
            },
            usage,
        };
        if continue_turn {
            self.lock_store()?
                .append(&[assistant.into_entry(turn, ResponseTermination::Completed)?])?;
            Ok(false)
        } else {
            self.commit_assistant(turn, assistant, Vec::new(), Vec::new())
                .map(|(committed, _)| committed.end.is_some())
        }
    }

    /// Commit the assistant and ready boundary inputs atomically. Failed writes
    /// leave both unpublished; only real queued input keeps a text-only turn open.
    pub(crate) fn commit_assistant(
        &self,
        turn: u64,
        assistant: AssistantRecord,
        steering: Vec<Message>,
        completion: Vec<crate::CompletionNotice>,
    ) -> Result<(CommittedAssistant, CommittedInputEntries), SessionError> {
        let mut store = self.lock_store()?;
        let change = store
            .working
            .plan_assistant(turn, assistant, steering, completion)?;
        store.commit_turn_change(change)
    }

    /// Retain the public prefix and fail the Turn in the same commit.
    pub(crate) fn close_output_limited_answer(
        &self,
        turn: u64,
        assistant: AssistantRecord,
    ) -> Result<(u64, u64), SessionError> {
        let mut store = self.lock_store()?;
        let change = store.working.plan_output_limited_answer(turn, assistant)?;
        store.commit_turn_change(change)
    }

    /// Publish a truncated assistant attempt and every unexecuted call's
    /// synthetic result together. A crash cannot leave these calls pending
    /// and falsely classify their effects as unknown on reopen.
    pub(crate) fn record_truncated_assistant(
        &self,
        turn: u64,
        assistant: AssistantRecord,
    ) -> Result<(u64, Vec<crate::ToolSettlement>), SessionError> {
        let mut store = self.lock_store()?;
        let change = store.working.plan_truncated_assistant(turn, assistant)?;
        store.commit_turn_change(change)
    }

    #[cfg(test)]
    pub(crate) fn record_steerings(
        &self,
        turn: u64,
        inputs: Vec<Message>,
    ) -> Result<(), SessionError> {
        self.record_inputs(turn, inputs, Vec::new()).map(|_| ())
    }

    pub(crate) fn steering_slot_open(&self, turn: u64) -> Result<bool, SessionError> {
        let store = self.lock_store()?;
        if store.working.state.active != Some(turn) || !store.working.state.pending.is_empty() {
            return Err(SessionError::InvalidHistory);
        }
        Ok(!store.working.state.steering_waits_for_response)
    }

    pub(crate) fn record_inputs(
        &self,
        turn: u64,
        inputs: Vec<Message>,
        completion: Vec<crate::CompletionNotice>,
    ) -> Result<CommittedInputEntries, SessionError> {
        if inputs.is_empty() && completion.is_empty() {
            return Ok(CommittedInputEntries::default());
        }
        let mut store = self.lock_store()?;
        let change = store.working.plan_inputs(turn, inputs, completion)?;
        store.commit_turn_change(change)
    }

    #[cfg(test)]
    pub(crate) fn record_tool_result(
        &self,
        turn: u64,
        result: ToolResult,
    ) -> Result<(), SessionError> {
        self.record_tool_result_with_context(
            turn,
            result,
            crate::ToolResultProjection::Observed,
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn record_tool_result_with_context(
        &self,
        turn: u64,
        result: ToolResult,
        projection: crate::ToolResultProjection,
        context: Option<ModelContextSnapshot>,
    ) -> Result<(), SessionError> {
        let occurrence = self.tool_occurrence(turn, &result.call_id)?;
        self.record_tool_settlement_with_context(
            turn,
            occurrence,
            crate::ToolSettlement::observed(result, projection),
            context,
        )
    }

    pub(crate) fn record_tool_settlement_with_context(
        &self,
        turn: u64,
        occurrence: crate::ToolOccurrence,
        result: crate::ToolSettlement,
        context: Option<ModelContextSnapshot>,
    ) -> Result<(), SessionError> {
        let mut store = self.lock_store()?;
        let change = store
            .working
            .plan_settlement(turn, occurrence, result, context)?;
        store.commit_turn_change(change)
    }

    #[cfg(test)]
    pub(crate) fn tool_occurrence(
        &self,
        turn: u64,
        call_id: &str,
    ) -> Result<crate::ToolOccurrence, SessionError> {
        let store = self.lock_store()?;
        if store.working.state.active != Some(turn) {
            return Err(SessionError::InvalidHistory);
        }
        store
            .working
            .state
            .pending
            .iter()
            .find(|pending| pending.call_id == call_id)
            .map(|pending| pending.occurrence)
            .ok_or(SessionError::InvalidHistory)
    }

    pub(crate) fn record_child_intent(
        &self,
        turn: u64,
        intent: crate::ChildIntent,
    ) -> Result<(), SessionError> {
        let mut store = self.lock_store()?;
        store.append(&[SessionEntry::ChildToolAdmitted { turn, intent }])
    }

    pub(crate) fn record_child_outcome(
        &self,
        turn: u64,
        parent: crate::ToolOccurrence,
        child: usize,
        outcome: crate::ChildOutcome,
    ) -> Result<crate::ChildOutcome, SessionError> {
        let entry = SessionEntry::ChildToolResult {
            turn,
            parent,
            child,
            outcome,
        };
        let mut store = self.lock_store()?;
        store.append(std::slice::from_ref(&entry))?;
        let SessionEntry::ChildToolResult { outcome, .. } = entry else {
            unreachable!()
        };
        Ok(outcome)
    }

    pub(crate) fn end_turn(
        &self,
        turn: u64,
        reason: TurnEndReason,
        unstarted: &BTreeSet<String>,
    ) -> Result<TurnClosure, SessionError> {
        let mut store = self.lock_store()?;
        let change = store.working.plan_turn_end(turn, reason, unstarted)?;
        store.commit_turn_change(change)
    }
}

// Hold the checked source snapshot through destination creation, so the
// captured bytes and journal references cannot come from different cuts.
struct CopyCut<'a> {
    snapshot: rusqlite::Transaction<'a>,
    revision: u64,
    boundary: Option<ForkBoundary>,
}

impl CopyCut<'_> {
    fn materialize(self, path: &Path, cwd: Option<&Path>) -> Result<Session, SessionError> {
        let entries = copy_entries(&self.snapshot, self.revision, self.boundary.as_ref())?;
        Session::create_initial(
            path,
            cwd,
            uuid::Uuid::new_v4(),
            &entries,
            Some(ArtifactSource::Pinned(&self.snapshot)),
        )
    }
}

/// Original coordinates are preserved, including prior alternative branches
/// and compaction facts. Only the prefix through this boundary is copied.
struct ForkBoundary {
    through: u64,
    head: u64,
    point: ForkPoint,
}

impl ForkBoundary {
    fn locate(index: &ContextIndex, point: ForkPoint) -> Result<Self, SessionError> {
        match point {
            ForkPoint::BeforeTurn(turn) => {
                let location = index
                    .turn_location(turn)
                    .ok_or(SessionError::InvalidForkPoint)?;
                Ok(Self {
                    through: location.start - 1,
                    head: index.parent(location.start),
                    point,
                })
            }
            ForkPoint::AfterTurn(turn) => {
                let end = index
                    .turn_location(turn)
                    .and_then(|location| location.end)
                    .ok_or(SessionError::InvalidForkPoint)?;
                Ok(Self {
                    through: end,
                    head: end,
                    point,
                })
            }
        }
    }

    fn before_model(&self, connection: &Connection) -> Result<Option<ModelRef>, SessionError> {
        let ForkPoint::BeforeTurn(turn) = self.point else {
            return Ok(None);
        };
        match read_entry(connection, self.through + 1)? {
            SessionEntry::TurnStarted {
                turn: admitted,
                model,
                ..
            } if admitted == turn => Ok(Some(model)),
            _ => Err(SessionError::InvalidHistory),
        }
    }

    fn read_prefix(&self, connection: &Connection) -> Result<Vec<SessionEntry>, SessionError> {
        let entries = read_entries_through(connection, self.through)?;
        if let ForkPoint::AfterTurn(turn) = self.point
            && !matches!(entries.last(), Some(SessionEntry::TurnEnded { turn: ended, .. }) if *ended == turn)
        {
            return Err(SessionError::InvalidHistory);
        }
        Ok(entries)
    }
}

fn copy_entries(
    connection: &Connection,
    revision: u64,
    boundary: Option<&ForkBoundary>,
) -> Result<Vec<SessionEntry>, SessionError> {
    let entries = if let Some(boundary) = boundary {
        let mut entries = boundary.read_prefix(connection)?;
        if let Some(model) = boundary.before_model(connection)? {
            entries.push(SessionEntry::ModelSelected { model });
        }
        entries
    } else {
        read_entries_through(connection, revision)?
    };
    Ok(without_delivery_keys(entries))
}

fn without_delivery_keys(mut entries: Vec<SessionEntry>) -> Vec<SessionEntry> {
    // Conversation/context copying is not acceptance of external deliveries.
    for entry in &mut entries {
        if let SessionEntry::TurnStarted { request, .. } = entry {
            *request = None;
        }
    }
    entries
}

fn pending_results(
    turn: u64,
    pending: &[PendingTool],
    unstarted: &BTreeSet<String>,
) -> Vec<SessionEntry> {
    pending
        .iter()
        .flat_map(|pending| {
            pending.delegations.unknowns().chain(
                pending
                    .children
                    .iter()
                    .map(|child| SessionEntry::ChildToolResult {
                        turn,
                        parent: pending.occurrence,
                        child: *child,
                        outcome: crate::ChildOutcome::Unknown,
                    })
                    .chain(std::iter::once(SessionEntry::ToolResult {
                        turn,
                        result: pending_settlement(pending, unstarted),
                    })),
            )
        })
        .collect()
}

fn pending_settlement(
    pending: &PendingTool,
    unstarted: &BTreeSet<String>,
) -> crate::ToolSettlement {
    crate::ToolSettlement {
        call_id: pending.call_id.clone(),
        name: pending.name.clone(),
        outcome: if unstarted.contains(&pending.call_id) {
            crate::ToolOutcome::NotDispatched {
                reason: "the operation ended before dispatch".into(),
            }
        } else {
            crate::ToolOutcome::Unknown
        },
    }
}

pub(crate) fn summary_message(through_entry: u64, summary: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![Content::Text(format!(
            "Earlier conversation summary (selected context through entry {through_entry} was compacted; original committed records remain in Session history):\n{summary}"
        ))],
        provider_replay: None,
    }
}

#[cfg(test)]
fn default_tool_activities(message: &Message) -> Vec<StoredToolActivity> {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            Content::ToolCall(call) => Some(StoredToolActivity {
                call_id: call.id.clone(),
                activity: ToolActivity::external(call.name.clone()),
            }),
            _ => None,
        })
        .collect()
}

fn validate_tool_activities(
    message: &Message,
    activities: &[StoredToolActivity],
) -> Result<(), SessionError> {
    let call_ids = message
        .content
        .iter()
        .filter_map(|part| match part {
            Content::ToolCall(call) => Some(call.id.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    if call_ids.len() != activities.len()
        || call_ids
            .iter()
            .zip(activities)
            .any(|(call_id, activity)| *call_id != activity.call_id)
    {
        return Err(SessionError::InvalidHistory);
    }
    Ok(())
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("completion inbox belongs to another receiving Session")]
    CompletionTargetMismatch,
    #[error("context changed since this preview; inspect history again")]
    StaleContextPosition,
    #[error("journal bookmark is for a different journal or past the acknowledged revision")]
    InvalidJournalBookmark,
    #[error("journal continuation does not match its acknowledged cut")]
    InvalidJournalContinuation,
    #[error(
        "saved Session model changed during binding preparation; reopen it to use the current model"
    )]
    StaleBindingModel,
    #[error("in-memory Session capture limit reached; full bytes were not retained")]
    ArtifactStorageFull,
    #[error("this operation requires an in-memory Session")]
    MemorySessionRequired,
    #[error("context selection must use a committed, complete call/result boundary")]
    InvalidContextPoint,
    #[error("authority scope must be nonblank, at most 1024 bytes, without control characters")]
    InvalidAuthorityScope,
    #[error("continuation authority or executable declarations changed or are unavailable")]
    RecoveryAuthorityChanged,
    #[error("recovery checkpoint is stale, belongs to another Session, or the Turn has ended")]
    StaleRecoveryPoint,
    #[error("delegation infrastructure failed: {0}")]
    DelegationInfrastructure(String),
    /// Infrastructure failed after the parent's joined outcome was committed.
    #[error("{error}")]
    DelegationSettledFailure {
        receipt: Box<crate::DelegationReceipt>,
        #[source]
        error: Box<SessionError>,
    },
    #[error("child resume refused: {0}")]
    DelegationTargetUnavailable(String),
    #[error("session does not exist")]
    NotFound,
    #[error("session has an active operation")]
    OperationActive,
    #[error(transparent)]
    Operation(OperationError),
    #[error("session is already open for writing")]
    AlreadyOpen,
    #[error("hard-linked session databases are unsupported; use Session clone or fork")]
    HardLinkedDatabase,
    #[error("invalid session path")]
    InvalidPath,
    #[error("this operation requires a file-backed Session")]
    FileLocationRequired,
    #[error("file-backed Sessions are not supported on this platform")]
    FilePlatformUnsupported,
    #[error("invalid working directory")]
    InvalidWorkingDirectory,
    #[error("artifact offset or page limit is out of range")]
    InvalidArtifactRange,
    #[error("tool evidence selection changed; reopen the tool inspector")]
    StaleToolEvidence,
    #[error("selected tool has no committed command observation at this cut")]
    ToolCaptureNotObserved,
    #[error("capture index {index} is out of range ({retained} retained captures)")]
    ToolCaptureOutOfRange { index: usize, retained: usize },
    #[error("retained artifact {0} has no stored receipt")]
    ArtifactUnavailable(uuid::Uuid),
    #[error("retained artifact {id} is corrupt: {reason}")]
    CorruptArtifact {
        id: uuid::Uuid,
        reason: &'static str,
    },
    #[error("no committed result references artifact {0}")]
    ArtifactNotReferenced(uuid::Uuid),
    #[error("Session storage failed: {0}")]
    Storage(String),
    #[error("Session resource admission is closed")]
    RetirementClosed,
    #[error("Session shutdown failed: {0}")]
    Shutdown(String),
    #[error("session inspection interrupted")]
    InspectionCancelled,
    #[error("invalid or inconsistent session history")]
    InvalidHistory,
    #[error("invalid session database")]
    InvalidDatabase,
    #[error("unsupported session format version {0}")]
    UnsupportedFormat(u32),
    #[error("prompt is empty")]
    EmptyPrompt,
    #[error("user shell command cancelled before start")]
    UserShellCancelled,
    #[error("user input must contain text or valid images")]
    InvalidUserInput,
    #[error(
        "request scope and ID must be nonblank, at most 256 bytes each, without control characters"
    )]
    InvalidRequestKey,
    #[error("request identity was already accepted with different input")]
    RequestConflict,
    #[error("session name must be at most 120 bytes without control characters")]
    InvalidName,
    #[error("selected Turn boundary does not exist or has not ended")]
    InvalidForkPoint,
    #[error("session entry exceeds storage limit")]
    EntryTooLarge,
    #[error("turn identifier space exhausted")]
    TurnIdExhausted,
    /// This operation reached COMMIT, or failed to confirm its rollback.
    /// Its durable outcome must be reconciled by reopening, never assumed
    /// safely unaccepted from the still-unpublished in-memory projection.
    #[error(
        "session transaction outcome is uncertain: {error}; rollback error: {rollback_error:?}"
    )]
    CommitUncertain {
        /// Original write error, or the error returned by COMMIT.
        #[source]
        error: Box<SessionError>,
        /// Failure of the explicit rollback after a write error. `None` means
        /// COMMIT failed, not that a rollback was confirmed successful.
        rollback_error: Option<rusqlite::Error>,
    },
    /// A live owner reached a different journal, even if its tail matched.
    #[error("session journal identity changed before write; reopen the Session")]
    JournalIdentityChanged,
    /// The prepared operation did not write; its working projection is stale.
    #[error(
        "session journal changed before append (expected tail {expected_tail}, found {actual:?}); reopen the Session"
    )]
    JournalFrontierChanged {
        expected_tail: u64,
        actual: Option<i64>,
    },
    /// A previous operation faulted this Store. This operation was not admitted.
    #[error("session store is faulted; reopen the Session")]
    StoreFaulted,
    #[error("session mutex was poisoned")]
    Poisoned,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl SessionError {
    /// Whether this operation's commit outcome is uncertain. A subsequent
    /// `StoreFaulted` refusal is not an uncertain commit of that operation.
    /// Typed artifact I/O wrappers preserve the same classification.
    pub fn is_commit_uncertain(&self) -> bool {
        match self {
            Self::CommitUncertain { .. } => true,
            Self::Io(error) => error
                .get_ref()
                .and_then(|source| source.downcast_ref::<Self>())
                .is_some_and(Self::is_commit_uncertain),
            _ => false,
        }
    }
}

impl OperationFailure for SessionError {
    fn expected_cancellation(&self) -> bool {
        matches!(self, Self::UserShellCancelled)
    }
}

impl From<OperationError> for SessionError {
    fn from(error: OperationError) -> Self {
        match error {
            OperationError::Active => Self::OperationActive,
            other => Self::Operation(other),
        }
    }
}

#[cfg(test)]
mod artifacts_tests;
#[cfg(test)]
mod store_tests;
#[cfg(test)]
mod tests;
