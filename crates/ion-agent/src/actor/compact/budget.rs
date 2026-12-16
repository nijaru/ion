use std::borrow::Cow;

use ion_ai::{ModelContext, ReplaySource};
use ion_session::{AttemptId, ContextConfig, Entry, MachineError, Record, Seq, project_pruned};

use super::context::attempt_context;
use crate::{RuntimeError, RuntimeProfile, actor::store::Owner};

pub(super) struct Budget<'a> {
    pub records: Cow<'a, [Record]>,
    pub source: ReplaySource,
    pub limit: usize,
    pub checkpoint: usize,
    pub rev: Seq,
    cfg: &'a ContextConfig,
    overflow: Option<AttemptId>,
}

impl<'a> Budget<'a> {
    pub fn new(
        s: &'a Owner,
        desired: ModelContext,
        profile: &'a RuntimeProfile,
        overflow: Option<AttemptId>,
    ) -> Result<Self, RuntimeError> {
        let (head, mut env) = s.envelope(desired)?;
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
        // Compare the rejected request (with its full history) to a fresh
        // checkpoint. A retry must shrink even if the original fit locally.
        let current = env.bytes();
        if overflow.is_some() {
            let size = ion_session::context::estimate_with_recent(
                &records,
                &env.source,
                cfg.keep_recent_turns,
                current,
            );
            limit = limit.min(size.saturating_sub(1));
        }
        let checkpoint = if env.req.reset_history(env.source.api) {
            env.bytes()
        } else {
            current
        };
        Ok(Self {
            records,
            cfg,
            overflow,
            source: env.source,
            limit,
            checkpoint,
            rev: head.rev,
        })
    }

    pub fn fits(&self, entry: &Entry) -> bool {
        let Some(seq) = self.rev.0.checked_add(1) else {
            return false;
        };
        let Entry::Compaction {
            covered_through, ..
        } = entry
        else {
            return false;
        };
        let keep = self.records.partition_point(|r| r.seq <= *covered_through);
        let mut records = self.records[keep..].to_vec();
        records.push(Record {
            seq: Seq(seq),
            entry: entry.clone(),
        });
        let target = &self.source;
        ion_session::context::estimate_with_recent(
            &records,
            target,
            self.cfg.keep_recent_turns,
            self.checkpoint,
        ) <= self.limit
            || self
                .overflow
                .and_then(|attempt| {
                    project_pruned(&records, attempt, target, self.cfg, self.checkpoint)
                })
                .is_some_and(|(_, out)| out.estimated_bytes <= self.limit)
    }
}
