use std::borrow::Cow;

use ion_ai::{ModelContext, ReplaySource};
use ion_session::{MachineError, Record, Seq, context::RetryBudget};

use crate::turn::attempt_context;
use crate::{RuntimeError, RuntimeProfile, actor::store::Owner};

/// Charge the complete handoff prompt, including escaped transcript and system
/// text. Never truncate a prefix while claiming the checkpoint covers it all.
pub(super) fn check_summary(
    req: &ion_ai::Request,
    window: Option<u64>,
) -> Result<(), ion_ai::WireError> {
    if let Some(window) = window {
        let input = window.saturating_sub(u64::from(req.max_output));
        let bytes = ion_ai::json_len(req)
            .map_err(|err| ion_ai::WireError::InvalidRequest(err.to_string()))?;
        if bytes > ion_session::context::bytes_for_tokens(input) {
            return Err(ion_ai::WireError::ContextOverflow(
                "Transcript exceeds the compaction model's input budget".into(),
            ));
        }
    }
    Ok(())
}

pub(super) struct Budget<'a> {
    pub records: Cow<'a, [Record]>,
    pub source: ReplaySource,
    pub room: usize,
    pub session: ion_session::SessionId,
    pub rev: Seq,
}

impl<'a> Budget<'a> {
    pub fn new(
        s: &'a Owner,
        desired: ModelContext,
        profile: &RuntimeProfile,
        overflow: Option<RetryBudget>,
    ) -> Result<Self, RuntimeError> {
        let (head, mut env) = s.envelope(desired, profile)?;
        let cfg = &profile.context;
        let mut limit = cfg.max_input_bytes.saturating_sub(cfg.reply_reserve_bytes);
        // A checkpoint invalidates reported usage. Its entire projection must
        // fit the same estimate that will govern the next request.
        if let Some(tokens) = profile.compaction.input_tokens() {
            limit = limit.min(ion_session::context::bytes_for_tokens(tokens));
        }
        // A steer admitted during summarization belongs to the next attempt.
        let records = match head.active {
            Some(active) => attempt_context(s.context(), active.last_attempt_input_rev),
            None if overflow.is_some() => return Err(MachineError::NoActiveTurn.into()),
            None => Cow::Borrowed(s.context()),
        };
        // The current profile can differ from the one that overflowed.
        if let Some(budget) = overflow {
            limit = limit.min(budget.original_bytes.saturating_sub(1));
        }
        env.req.native_summary = None;
        env.req.reset_history(env.source.api);
        Ok(Self {
            records,
            room: limit.saturating_sub(env.bytes()),
            source: env.source,
            session: head.session,
            rev: head.rev,
        })
    }
}
