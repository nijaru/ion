mod custody;

use std::sync::Arc;

use ion_ai::{ContentPart, Message, Role, StopReason};

use super::{
    ActiveTurnSummary, Entry, JournalError, JournalHead, QueuedCall, Record, ReplayPolicy,
    Scheduled, TurnOutcome, next_seq, transition,
};
use crate::{AttemptId, OccurrenceId, Seq, SessionId, ToolStatus, TurnId};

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
            scratch: Default::default(),
            agent: None,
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
        if active.batch_empty()
            && active.in_flight_attempt.is_none()
            && (active.delegations.is_empty()
                || (active.joining.is_none() && (!active.parked() || active.steer_pending)))
        {
            return Err(transition(
                "turn must settle, dispatch, or wait for delegated work",
            ));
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
            let (prompt, operator, facts) = match &rec.entry {
                Entry::TurnStarted {
                    input, origin, key, ..
                } if input.is_user_input()
                    && (*origin == crate::PromptOrigin::User || key.is_none())
                    && (*origin != crate::PromptOrigin::UserImage
                        || input
                            .parts
                            .iter()
                            .any(|p| matches!(p, ion_ai::ContentPart::Image(_)))) =>
                {
                    (Some(*origin), None, Arc::default())
                }
                Entry::OperatorStarted { call, facts, .. }
                    if ion_ai::validate_tool_args(&call.args).is_ok() =>
                {
                    (
                        None,
                        Some(call.queued(seq)),
                        facts.as_deref().into_iter().cloned().collect(),
                    )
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
                settled_through: head.rev,
                prompt,
                next_attempt: AttemptId(1),
                stopping: false,
                generation: 0,
                pending_intents: Default::default(),
                facts,
                children: Default::default(),
                nested_roots: Default::default(),
                unstarted_calls: operator.into_iter().map(|call| (call.occ, call)).collect(),
                delegations: Default::default(),
                joining: None,
                mail: Default::default(),
                quiet_pending: false,
                steer_pending: false,
                compact: None,
                unknown_tools: Vec::new(),
                unknown_report: false,
                final_reply: false,
                last_attempt_input_rev: Seq(0),
                context_pruned: false,
                keep_from: None,
                authority: None,
                unrecovered: 0,
                assistant_stop: None,
                model_aborted: false,
                in_flight_attempt: None,
                agent_prompt: None,
                agent_tool: None,
            }));
        }
        Entry::Handoff { excerpt } => {
            if head.rev.0 != 0 || excerpt.is_empty() || excerpt.len() > 9 * 1024 {
                return Err(transition("invalid initial handoff"));
            }
        }
        Entry::ModelSelected { model, peer_id } => {
            if head.agent.as_ref().is_some_and(|b| {
                b.provider != model.provider || Some(&b.peer_id) != peer_id.as_ref()
            }) {
                head.agent = None;
            }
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
                Entry::TurnJoining { outcome, .. } => {
                    if !active.batch_empty()
                        || active.in_flight_attempt.is_some()
                        || active.joining.is_some()
                        || active.delegations.is_empty()
                        || *outcome == TurnOutcome::Completed
                        || !active.can_end(outcome)
                    {
                        return Err(transition("invalid turn join"));
                    }
                    active.joining = Some(outcome.clone());
                    active.stopping = true;
                }
                Entry::TurnEnded { outcome, .. } => {
                    if !active.delegations.is_empty()
                        || !active.batch_empty()
                        || active.in_flight_attempt.is_some()
                        || !active.can_end(outcome)
                    {
                        return Err(transition("turn cannot end with this outcome"));
                    }
                    // Operators and failures before prompt intent never touched the peer.
                    if (active.agent_prompt.is_some() || active.assistant_stop.is_some())
                        && !matches!(outcome, TurnOutcome::Completed | TurnOutcome::Stopped)
                    {
                        head.agent = None;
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
                        || !active.delegations.is_empty()
                        || active.generation.checked_add(1) != Some(*generation)
                        || head.authority_hash.is_some_and(|old| old != hash)
                    {
                        return Err(transition("invalid recovery generation or authority"));
                    }
                    head.authority_hash = Some(hash);
                    active.authority = Some(authority.clone());
                    active.generation = *generation;
                    active.unrecovered = active.pending_intents.len() + active.children.len();
                    // A new owner can only abort an outstanding agent prompt.
                    if active.agent_prompt.is_none() {
                        if let Some(attempt) = active.in_flight_attempt.take() {
                            active.next_attempt = next_attempt(attempt)?;
                        }
                        if !active.is_operator()
                            && active.batch_empty()
                            && !active.stopping
                            && (!active.final_reply || active.steer_pending)
                        {
                            active.start_attempt(seq);
                        }
                    }
                }
                Entry::OpenQuestions { questions, .. } => {
                    if active.prompt != Some(crate::PromptOrigin::Continuation)
                        || active.in_flight_attempt != Some(AttemptId(1))
                        || active.mail.questions().len() != 0
                    {
                        return Err(transition("questions require a fresh continuation"));
                    }
                    for question in questions {
                        if question.kind != crate::MailKind::Question {
                            return Err(transition("invalid continued question"));
                        }
                        active.mail.record(question).map_err(transition)?;
                    }
                }
                Entry::MessageIntent { occ, mail, .. } => {
                    let root = active.children.get(occ).map_or(*occ, |c| c.root);
                    if active.is_operator()
                        || active.stopping
                        || active
                            .pending_intents
                            .get(&root)
                            .is_none_or(|p| p.generation != active.generation)
                    {
                        return Err(transition("message requires an active tool"));
                    }
                    active.mail.record(mail).map_err(transition)?;
                    active.nested_roots.insert(root);
                }
                Entry::AgentMessage { mail, input, .. } => {
                    if active.is_operator() || active.stopping || !input.is_user_input() {
                        return Err(transition("invalid agent message"));
                    }
                    active.mail.record(mail).map_err(transition)?;
                    if mail.kind.wakes() {
                        active.steer_pending = true;
                    } else {
                        active.quiet_pending = true;
                    }
                    active.defer_compaction();
                }
                Entry::Delegated {
                    occ, run, session, ..
                } => {
                    let child = active.children.get(occ);
                    let root = child.map_or(*occ, |c| c.root);
                    let intent = active
                        .pending_intents
                        .get(&root)
                        .ok_or_else(|| transition("delegation requires an active tool"))?;
                    let source = super::DelegationSource {
                        session: session.clone(),
                        tool: child.map_or(&intent.tool, |c| &c.tool).clone(),
                    };
                    if active.is_operator()
                        || active.stopping
                        || intent.generation != active.generation
                        || run.is_empty()
                        || session.0.is_empty()
                        || active.delegations.insert(run.clone(), source).is_some()
                    {
                        return Err(transition("delegation requires an active tool"));
                    }
                    // Even an idempotent wrapper cannot relaunch delegated work.
                    active.nested_roots.insert(root);
                    active.defer_compaction();
                }
                Entry::AgentReport {
                    run,
                    session,
                    status,
                    report,
                    input,
                    ..
                } => {
                    if active.delegations.remove(run).is_none_or(|source| {
                        source.session != *session
                            || report.as_ref().is_some_and(|r| r.tool != source.tool)
                    }) || !input.is_user_input()
                        || !matches!(
                            status,
                            ToolStatus::Ok
                                | ToolStatus::Error
                                | ToolStatus::Interrupted
                                | ToolStatus::Unknown
                        )
                    {
                        return Err(transition("report requires an outstanding delegation"));
                    }
                    active.unknown_report |= *status == ToolStatus::Unknown;
                    if !active.stopping {
                        active.steer_pending = true;
                    }
                }
                Entry::SteerAdmitted { input, .. } => {
                    if active.is_operator() || active.stopping || !input.is_user_input() {
                        return Err(transition("invalid steering input"));
                    }
                    active.steer_pending = true;
                    active.defer_compaction();
                }
                Entry::SteeringApplied { attempt, .. } => {
                    if active.parked() && active.steer_pending && active.next_attempt == *attempt {
                        active.start_attempt(seq);
                    } else if active.stopping
                        || !(active.steer_pending || active.quiet_pending)
                        || active.in_flight_attempt != Some(*attempt)
                    {
                        return Err(transition("no pending steering for this attempt"));
                    } else {
                        active.last_attempt_input_rev = seq;
                        active.steer_pending = false;
                        active.quiet_pending = false;
                    }
                }
                Entry::AgentPrompt {
                    attempt, binding, ..
                } => {
                    if active.in_flight_attempt != Some(*attempt)
                        || active.stopping
                        || active.agent_prompt.is_some()
                        || binding.as_ref().is_some_and(|b| {
                            b.external_session_id.is_empty()
                                || b.peer_id.is_empty()
                                || active
                                    .authority()
                                    .is_none_or(|a| a.model().provider != b.provider)
                        })
                    {
                        return Err(transition("invalid external agent dispatch"));
                    }
                    active.agent_prompt = Some(seq);
                    head.agent = binding
                        .as_ref()
                        .filter(|b| b.owner == head.session)
                        .cloned()
                        .map(Arc::new);
                }
                Entry::AgentProgress {
                    attempt, update, ..
                } => {
                    if active.agent_prompt.is_none() || active.in_flight_attempt != Some(*attempt) {
                        return Err(transition("no matching external agent prompt"));
                    }
                    active.agent_progress(update)?;
                }
                Entry::AssistantCommitted {
                    attempt,
                    input_rev,
                    msg,
                    facts,
                    stop,
                    ..
                } => {
                    if active.in_flight_attempt != Some(*attempt)
                        || active.agent_tool.is_some()
                        || active.last_attempt_input_rev != *input_rev
                        || msg.role != Role::Assistant
                    {
                        return Err(transition(
                            "assistant does not match the dispatched attempt",
                        ));
                    }
                    active.unknown_tools.clear();
                    active.unknown_report = false;
                    let count = validate_tool_batch(&msg.parts).map_err(transition)?;
                    if active.agent_prompt.take().is_none() {
                        head.agent = None;
                    } else if count != 0 {
                        return Err(transition("external agent cannot dispatch local tools"));
                    }
                    if !facts.is_empty() && count != facts.len() {
                        return Err(transition("tool facts do not match the batch"));
                    }
                    active.facts = Arc::from(facts.as_slice());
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
                Entry::AgentSetupFailed { attempt, .. }
                | Entry::AgentInterrupted { attempt, .. }
                | Entry::ModelAborted { attempt, .. }
                    if active.in_flight_attempt == Some(*attempt)
                        && active.agent_tool.is_none()
                        && active.agent_prompt.is_some()
                            == matches!(entry, Entry::AgentInterrupted { .. }) =>
                {
                    if !matches!(entry, Entry::AgentSetupFailed { .. }) {
                        head.agent = None;
                    }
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
                Entry::ToolIntent { .. }
                | Entry::ToolResult { .. }
                | Entry::ChildToolIntent { .. }
                | Entry::ChildToolObserved { .. } => {
                    custody::apply(active, seq, head.model_context.as_deref(), entry)?;
                    if let Some(next) = entry.scratch_update()? {
                        head.scratch = next.clone();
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
    fn agent_progress(&mut self, update: &crate::AgentUpdate) -> Result<(), JournalError> {
        use crate::AgentUpdate::Tool;
        let Tool {
            occ,
            id,
            tool,
            facts,
            status,
            execution: Some(result),
            output,
        } = update
        else {
            return Ok(());
        };
        if occ.map(|o| o.seq) != self.agent_prompt || facts.is_none() || !result.evidence.valid() {
            return Err(transition("invalid local agent tool observation"));
        }
        if status.is_none() {
            if self.agent_tool.is_some()
                || !output.is_empty()
                || !result.evidence.is_empty()
                || !result.images.is_empty()
            {
                return Err(transition("invalid local agent tool intent"));
            }
            self.agent_tool = Some(Arc::new(update.clone()));
        } else {
            let Some(Tool {
                occ: prior,
                id: call,
                tool: name,
                facts: description,
                ..
            }) = self.agent_tool.as_deref()
            else {
                return Err(transition("missing local agent tool intent"));
            };
            if (prior, call, name, description) != (occ, id, tool, facts) {
                return Err(transition("local agent tool changed after dispatch"));
            }
            self.agent_tool = None;
        }
        Ok(())
    }

    /// Read the same occurrence's committed description on launch and retry.
    pub fn tool_facts(
        &self,
        occ: crate::OccurrenceId,
    ) -> Option<std::borrow::Cow<'_, crate::ToolFacts>> {
        let intent = self.pending_intents.get(&occ)?;
        Some(crate::ToolFacts::resolve(
            self.facts.get(usize::from(occ.idx)),
            &intent.tool,
            &intent.args,
        ))
    }

    pub fn check_message(&self, mail: &crate::Mail) -> Result<(), &'static str> {
        self.mail.check(mail)
    }

    pub fn is_user_prompt(&self) -> bool {
        matches!(
            self.prompt,
            Some(crate::PromptOrigin::User | crate::PromptOrigin::UserImage)
        )
    }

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

    pub(crate) fn batch_empty(&self) -> bool {
        self.unstarted_calls.is_empty()
            && self.pending_intents.is_empty()
            && self.children.is_empty()
    }

    fn start_attempt(&mut self, seq: Seq) {
        self.final_reply = false;
        self.in_flight_attempt = Some(self.next_attempt);
        self.last_attempt_input_rev = seq;
        self.steer_pending = false;
        self.quiet_pending = false;
        self.assistant_stop = None;
        self.model_aborted = false;
    }

    fn defer_compaction(&mut self) {
        if let Some(Scheduled::AfterBatch(req)) = &mut self.compact {
            self.compact = Some(Scheduled::AfterTurn(req.instructions.take()));
        }
    }

    pub(crate) fn parked(&self) -> bool {
        !self.stopping
            && self.batch_empty()
            && self.in_flight_attempt.is_none()
            && (self.final_reply || self.assistant_stop == Some(StopReason::EndTurn))
    }

    fn can_end(&self, outcome: &TurnOutcome) -> bool {
        if let Some(expected) = &self.joining {
            return outcome == expected;
        }
        if self.is_operator() && !self.stopping {
            return *outcome == TurnOutcome::Completed;
        }
        if self.agent_prompt.is_some() {
            return self.model_aborted && matches!(outcome, TurnOutcome::Failed(_));
        }
        match (outcome, &self.assistant_stop) {
            (TurnOutcome::Stopped, _) => self.stopping,
            _ if self.stopping => false,
            (TurnOutcome::Completed, _) if self.final_reply => {
                !self.steer_pending && self.unknown_tools.is_empty()
            }
            (TurnOutcome::Failed(_), _) if self.final_reply => !self.unknown_tools.is_empty(),
            (TurnOutcome::Failed(_), _)
                if (self.unknown_report || !self.unknown_tools.is_empty())
                    && self.after_batch().is_some() =>
            {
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
        context: Option<&ion_ai::ModelContext>,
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
            ion_ai::validate_tool_args(args)?;
        }
    }
    Ok(ids.len())
}
