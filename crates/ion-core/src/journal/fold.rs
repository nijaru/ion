mod custody;

use std::sync::Arc;

use ion_wire::{ContentPart, Message, Role, StopReason};

use super::{
    ActiveTurnSummary, Entry, JournalError, JournalHead, PendingIntent, QueuedCall, Record,
    ReplayPolicy, Scheduled, ToolStatus, TurnOutcome, next_seq, transition,
};
use crate::{AttemptId, OccurrenceId, Seq, SessionId, TurnId};

impl JournalHead {
    pub(crate) fn empty(session: SessionId) -> Self {
        Self {
            session,
            rev: Seq(0),
            next_turn: TurnId(1),
            last_activity_ms: None,
            active: None,
            authority_hash: None,
            model_context: None,
            covered: Seq(0),
        }
    }
}

pub fn fold_head(session: SessionId, records: &[Record]) -> Result<JournalHead, JournalError> {
    let mut head = JournalHead::empty(session);
    for rec in records {
        apply_entry(&mut head, rec, |seq| {
            Ok(records
                .binary_search_by_key(&seq, |r| r.seq)
                .is_ok_and(|i| matches!(records[i].entry, Entry::TurnEnded { .. })))
        })?;
    }
    validate_cut(&head)?;
    Ok(head)
}

pub(crate) fn validate_cut(head: &JournalHead) -> Result<(), JournalError> {
    if let Some(active) = &head.active {
        if active.is_operator()
            && (!active.unstarted_calls.is_empty() || active.pending_intents.len() != 1)
        {
            return Err(transition("operator admission must commit its intent"));
        }
        if active.generation == 0 {
            return Err(transition("start must bind authority in the same commit"));
        }
        if active.unrecovered != 0 {
            return Err(transition(
                "recovery must resolve or redispatch every pending intent",
            ));
        }
        if active.unstarted_calls.values().any(|call| {
            active
                .direct_policy(head.model_context.as_deref(), &call.tool)
                .is_none()
        }) {
            return Err(transition(
                "undeclared tool must be rejected in the assistant commit",
            ));
        }
        if active.batch_empty() && active.in_flight_attempt.is_none() {
            return Err(transition("turn must settle when no work remains"));
        }
    }
    Ok(())
}

pub(crate) fn apply_entry(
    head: &mut JournalHead,
    rec: &Record,
    boundary: impl FnOnce(Seq) -> Result<bool, JournalError>,
) -> Result<(), JournalError> {
    let seq = rec.seq;
    if seq != next_seq(head.rev)? {
        return Err(transition("nonconsecutive journal revision"));
    }
    match &rec.entry {
        Entry::TurnStarted { turn, .. } | Entry::OperatorStarted { turn, .. } => {
            if head.active.is_some() || *turn != head.next_turn {
                return Err(transition("invalid turn start"));
            }
            let (prompt, operator) = match &rec.entry {
                Entry::TurnStarted {
                    input, origin, key, ..
                } if input.role == Role::User
                    && (*origin == crate::PromptOrigin::User || key.is_none()) =>
                {
                    (Some(*origin), None)
                }
                Entry::OperatorStarted { call, .. } if call.args.is_object() => {
                    (None, Some(call.queued(seq)))
                }
                _ => return Err(transition("invalid turn input")),
            };
            head.next_turn = TurnId(
                turn.0
                    .checked_add(1)
                    .ok_or_else(|| transition("turn ID exhausted"))?,
            );
            head.authority_hash = None;
            head.active = Some(Arc::new(ActiveTurnSummary {
                turn: *turn,
                prompt,
                next_attempt: AttemptId(1),
                stopping: false,
                generation: 0,
                pending_intents: Default::default(),
                children: Default::default(),
                nested_roots: Default::default(),
                unstarted_calls: operator.into_iter().map(|call| (call.occ, call)).collect(),
                steer_pending: false,
                compact: None,
                unseen_unknown: false,
                last_attempt_input_rev: Seq(0),
                context_pruned: false,
                keep_from: None,
                authority: None,
                unrecovered: 0,
                assistant_stop: None,
                model_aborted: false,
                in_flight_attempt: None,
            }));
        }
        Entry::ModelSelected { model } => {
            if head.active.is_some() || model.provider.0.is_empty() || model.model.0.is_empty() {
                return Err(transition("invalid model selection"));
            }
        }
        Entry::Compaction {
            covered_through, ..
        } => {
            if *covered_through <= head.covered
                || *covered_through > head.rev
                || !boundary(*covered_through)?
            {
                return Err(transition(
                    "compaction must advance to a settled turn boundary",
                ));
            }
            head.covered = *covered_through;
            head.model_context = None;
        }
        entry => {
            let active = head
                .active
                .as_mut()
                .filter(|a| Some(a.turn) == entry.turn())
                .ok_or_else(|| transition("entry does not match the active turn"))?;
            let active = Arc::make_mut(active);
            if active.generation == 0 && !matches!(entry, Entry::TurnResumed { .. }) {
                return Err(transition("turn authority is missing"));
            }
            match entry {
                Entry::TurnEnded { outcome, .. } => {
                    if !active.batch_empty()
                        || active.in_flight_attempt.is_some()
                        || !active.can_end(outcome)
                    {
                        return Err(transition("turn cannot end with this outcome"));
                    }
                    head.active = None;
                    head.authority_hash = None;
                }
                Entry::TurnResumed {
                    authority,
                    generation,
                    ..
                } => {
                    let hash = authority.hash();
                    if !authority.valid()
                        || active.generation.checked_add(1) != Some(*generation)
                        || head.authority_hash.is_some_and(|old| old != hash)
                    {
                        return Err(transition("invalid recovery generation or authority"));
                    }
                    head.authority_hash = Some(hash);
                    active.authority = Some(authority.clone());
                    active.generation = *generation;
                    active.unrecovered = active.pending_intents.len() + active.children.len();
                    if let Some(attempt) = active.in_flight_attempt.take() {
                        active.next_attempt = next_attempt(attempt)?;
                    }
                    if !active.is_operator() && active.batch_empty() && !active.stopping {
                        active.start_attempt(seq);
                    }
                }
                Entry::SteerAdmitted { input, .. } => {
                    if active.is_operator() || active.stopping || input.role != Role::User {
                        return Err(transition("invalid steering input"));
                    }
                    active.steer_pending = true;
                    if let Some(Scheduled::AfterBatch(req)) = &mut active.compact {
                        active.compact = Some(Scheduled::AfterTurn(req.instructions.take()));
                    }
                }
                Entry::AssistantCommitted {
                    attempt,
                    input_rev,
                    msg,
                    stop,
                    ..
                } => {
                    if active.in_flight_attempt != Some(*attempt)
                        || active.last_attempt_input_rev != *input_rev
                        || msg.role != Role::Assistant
                    {
                        return Err(transition(
                            "assistant does not match the dispatched attempt",
                        ));
                    }
                    active.unseen_unknown = false;
                    validate_tool_batch(&msg.parts).map_err(transition)?;
                    for call in calls(seq, msg) {
                        if active.stopping
                            || !matches!(stop, StopReason::ToolUse | StopReason::EndTurn)
                        {
                            return Err(transition(
                                "tool call is outside the frozen authority or stop reason",
                            ));
                        }
                        active.unstarted_calls.insert(call.occ, call);
                    }
                    active.next_attempt = next_attempt(*attempt)?;
                    active.in_flight_attempt = None;
                    active.assistant_stop = Some(stop.clone());
                    if !active.stopping
                        && active.steer_pending
                        && *stop == StopReason::EndTurn
                        && active.batch_empty()
                    {
                        active.start_attempt(seq);
                    }
                }
                Entry::ModelAborted { attempt, .. }
                    if active.in_flight_attempt == Some(*attempt) =>
                {
                    active.in_flight_attempt = None;
                    active.model_aborted = true;
                }
                Entry::ModelContext {
                    attempt, change, ..
                } => {
                    let previous = head.model_context.as_deref();
                    let change = change
                        .as_deref()
                        .ok_or_else(|| transition("missing model context"))?;
                    let ctx = change
                        .apply(previous)
                        .ok_or_else(|| transition("invalid model context delta"))?;
                    let auth = active
                        .authority()
                        .ok_or_else(|| transition("missing authority"))?;
                    if active.stopping
                        || active.in_flight_attempt != Some(*attempt)
                        || ctx.source.model != *auth.model()
                        || ctx.active_tools().count() != auth.tools().len()
                        || ctx.active_tools().zip(auth.tools()).any(|(t, fp)| {
                            t.name != fp.name || t.schema_hash().ok() != Some(fp.schema_hash)
                        })
                        || previous == Some(&ctx)
                    {
                        return Err(transition("invalid model context change"));
                    }
                    head.model_context = Some(Arc::new(ctx));
                }
                Entry::ContextPruned {
                    attempt, keep_from, ..
                } => {
                    if active.stopping
                        || active.context_pruned
                        || active.keep_from.is_some_and(|prev| *keep_from <= prev)
                        || active.in_flight_attempt != Some(*attempt)
                        || *keep_from <= head.covered
                        || *keep_from > active.last_attempt_input_rev
                    {
                        return Err(transition("invalid active context pruning cut"));
                    }
                    active.context_pruned = true;
                    active.keep_from = Some(*keep_from);
                }
                Entry::AuthorityUpdated {
                    attempt, authority, ..
                } => {
                    if active.stopping
                        || active.in_flight_attempt != Some(*attempt)
                        || !active.batch_empty()
                        || !authority.valid()
                        || active
                            .authority
                            .as_ref()
                            .is_none_or(|old| old.model() != authority.model())
                    {
                        return Err(transition(
                            "authority can change only before a model attempt",
                        ));
                    }
                    active.last_attempt_input_rev = seq;
                    active.authority = Some(authority.clone());
                    head.authority_hash = Some(authority.hash());
                }
                Entry::ChildToolIntent { .. } | Entry::ChildToolObserved { .. } => {
                    custody::apply(active, seq, entry)?;
                }
                Entry::ToolIntent {
                    occ,
                    call_id,
                    tool,
                    args,
                    replay,
                    generation,
                    ..
                } => {
                    let policy = active.direct_policy(head.model_context.as_deref(), tool);
                    if active.stopping
                        || *generation != active.generation
                        || policy != Some(*replay)
                    {
                        return Err(transition("invalid tool dispatch custody"));
                    }
                    if let Some(call) = active.unstarted_calls.remove(occ) {
                        if call.call_id != *call_id || call.tool != *tool || call.args != *args {
                            return Err(transition(
                                "tool intent does not match the assistant call",
                            ));
                        }
                    } else {
                        let old = active.pending_intents.get(occ).filter(|p| {
                            p.generation < *generation
                                && p.replay == ReplayPolicy::Idempotent
                                && p.call_id == *call_id
                                && p.tool == *tool
                                && p.args == *args
                        });
                        if old.is_none() || active.nested_roots.contains(occ) {
                            return Err(transition(
                                "tool intent does not match queued or recoverable work",
                            ));
                        }
                        active.unrecovered -= 1;
                    }
                    active.pending_intents.insert(
                        *occ,
                        Arc::new(PendingIntent {
                            occ: *occ,
                            call_id: call_id.clone(),
                            tool: tool.clone(),
                            args: args.clone(),
                            replay: *replay,
                            generation: *generation,
                        }),
                    );
                }
                Entry::ToolResult {
                    occ,
                    call_id,
                    tool,
                    status,
                    artifact,
                    images,
                    compact,
                    ..
                } => {
                    if active.children.values().any(|child| child.root == *occ) {
                        return Err(transition("tool still owns pending child calls"));
                    }
                    active.unseen_unknown |= *status == ToolStatus::Unknown;
                    if let Some(req) = compact {
                        let intent = active.pending_intents.get(occ);
                        if active.prompt != Some(crate::PromptOrigin::User)
                            || active.compact.is_some()
                            || *status != ToolStatus::Ok
                            || tool != "compact"
                            || intent.is_none_or(|p| {
                                serde_json::from_value::<crate::CompactRequest>(p.args.clone())
                                    .as_ref()
                                    .ok()
                                    != Some(req)
                            })
                        {
                            return Err(transition("invalid compaction request"));
                        }
                        active.compact = Some(if active.steer_pending {
                            Scheduled::AfterTurn(req.instructions.clone())
                        } else {
                            Scheduled::AfterBatch(req.clone())
                        });
                    }
                    active.nested_roots.remove(occ);
                    let valid = if let Some(p) = active.pending_intents.remove(occ) {
                        let current = p.generation == active.generation;
                        if !current {
                            active.unrecovered -= 1;
                        }
                        p.call_id == *call_id
                            && p.tool == *tool
                            && (current || *status == ToolStatus::Unknown)
                    } else if let Some(call) = active.unstarted_calls.remove(occ) {
                        ((active.stopping && *status == ToolStatus::Skipped)
                            || (!active.stopping
                                && *status == ToolStatus::Error
                                && artifact.is_none()
                                && images.is_empty()))
                            && call.call_id == *call_id
                            && call.tool == *tool
                    } else {
                        false
                    };
                    if !valid {
                        return Err(transition("tool result does not match dispatched work"));
                    }
                    if !active.is_operator()
                        && active.batch_empty()
                        && !active.stopping
                        && active.after_batch().is_none()
                    {
                        // Only a completed batch creates a new keep boundary. Recovery
                        // and model retries must not unlock another cut by themselves.
                        active.context_pruned = false;
                        active.start_attempt(seq);
                    }
                }
                Entry::TurnStopRequested { .. } if !active.stopping => active.stopping = true,
                _ => return Err(transition("unexpected journal entry")),
            }
        }
    }
    head.rev = seq;
    head.last_activity_ms = head.last_activity_ms.max(rec.entry.activity());
    Ok(())
}

impl ActiveTurnSummary {
    pub fn is_operator(&self) -> bool {
        self.prompt.is_none()
    }

    pub fn authority(&self) -> Option<&crate::Authority> {
        self.authority.as_ref()
    }

    pub fn compaction_scheduled(&self) -> bool {
        self.compact.is_some()
    }

    pub(crate) fn after_batch(&self) -> Option<&crate::CompactRequest> {
        match &self.compact {
            Some(Scheduled::AfterBatch(req)) => Some(req),
            _ => None,
        }
    }

    fn batch_empty(&self) -> bool {
        self.unstarted_calls.is_empty()
            && self.pending_intents.is_empty()
            && self.children.is_empty()
    }

    fn start_attempt(&mut self, seq: Seq) {
        self.in_flight_attempt = Some(self.next_attempt);
        self.last_attempt_input_rev = seq;
        self.steer_pending = false;
        self.assistant_stop = None;
        self.model_aborted = false;
    }

    fn can_end(&self, outcome: &TurnOutcome) -> bool {
        if self.is_operator() && !self.stopping {
            return *outcome == TurnOutcome::Completed;
        }
        match (outcome, &self.assistant_stop) {
            (TurnOutcome::Stopped, _) => self.stopping,
            _ if self.stopping => false,
            (TurnOutcome::Failed(_), _) if self.unseen_unknown && self.after_batch().is_some() => {
                true
            }
            (TurnOutcome::Completed, _) if self.after_batch().is_some() => !self.steer_pending,
            (TurnOutcome::Completed, Some(StopReason::EndTurn)) => !self.steer_pending,
            (TurnOutcome::MaxTokens, Some(StopReason::MaxTokens)) => true,
            (
                TurnOutcome::Failed(_),
                Some(StopReason::ContentFilter | StopReason::ToolUse | StopReason::Other(_)),
            ) => true,
            (TurnOutcome::Failed(_) | TurnOutcome::MaxTokens, None) => self.model_aborted,
            _ => false,
        }
    }

    pub(crate) fn direct_policy(
        &self,
        context: Option<&ion_wire::ModelContext>,
        name: &str,
    ) -> Option<ReplayPolicy> {
        let replay = self.policy(name)?;
        if self.is_operator() {
            Some(ReplayPolicy::Unsafe)
        } else if context.is_some_and(|c| c.is_nested(name)) {
            None
        } else {
            Some(replay)
        }
    }

    pub(crate) fn policy(&self, name: &str) -> Option<ReplayPolicy> {
        Some(self.authority.as_ref()?.tool(name)?.replay)
    }
}

fn next_attempt(attempt: AttemptId) -> Result<AttemptId, JournalError> {
    attempt
        .0
        .checked_add(1)
        .map(AttemptId)
        .ok_or_else(|| transition("attempt ID exhausted"))
}

pub(crate) fn tool_calls(
    seq: Seq,
    msg: &Message,
) -> impl Iterator<Item = (OccurrenceId, &str, &str, &serde_json::Value)> {
    msg.parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::ToolCall { id, name, args, .. } => {
                Some((id.as_str(), name.as_str(), args))
            }
            _ => None,
        })
        .enumerate()
        .map_while(move |(idx, (id, name, args))| {
            Some((
                OccurrenceId {
                    seq,
                    idx: u16::try_from(idx).ok()?,
                },
                id,
                name,
                args,
            ))
        })
}

pub(crate) fn calls(seq: Seq, msg: &Message) -> impl Iterator<Item = QueuedCall> {
    tool_calls(seq, msg).map(|(occ, id, name, args)| QueuedCall {
        occ,
        call_id: id.into(),
        tool: name.into(),
        args: args.clone(),
    })
}

pub fn validate_tool_batch(parts: &[ContentPart]) -> Result<usize, &'static str> {
    let mut ids = std::collections::HashSet::new();
    for part in parts {
        if let ContentPart::ToolCall { id, args, .. } = part {
            if ids.len() == 128 {
                return Err("tool batch exceeds 128 calls");
            }
            if !ids.insert(id) {
                return Err("duplicate tool call ID");
            }
            if !args.is_object() {
                return Err("tool arguments must be an object");
            }
        }
    }
    Ok(ids.len())
}
