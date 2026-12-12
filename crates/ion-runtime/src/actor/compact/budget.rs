use std::borrow::Cow;

use ion_core::{AttemptId, ContextConfig, Entry, MachineError, Record, Seq, project_pruned};
use ion_wire::{Message, ModelContext, ReplaySource};

use super::context::attempt_context;
use crate::{RuntimeError, actor::store::Owner};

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
        cfg: &'a ContextConfig,
        overflow: Option<AttemptId>,
    ) -> Result<Self, RuntimeError> {
        let (head, mut env) = s.envelope(desired)?;
        let mut limit = cfg.max_input_bytes.saturating_sub(cfg.reply_reserve_bytes);
        let records = if overflow.is_some() {
            let active = head.active.ok_or(MachineError::NoActiveTurn)?;
            attempt_context(s.context(), active.last_attempt_input_rev)
        } else {
            Cow::Borrowed(s.context())
        };
        // Compare the rejected request (with its full history) to a fresh
        // checkpoint. A retry must shrink even if the original fit locally.
        let current = env.bytes();
        if overflow.is_some() {
            let size = ion_core::context::estimate_with_recent(
                &records,
                &env.source,
                cfg.keep_recent_turns,
                current,
            );
            limit = limit.min(size.saturating_sub(1));
        }
        let mut changed = false;
        if let Some(history) = &mut env.req.tool_history {
            changed = !history.is_empty();
            history.clear();
        }
        if let Some(history) = &mut env.req.settings_history {
            changed |= !history.systems.is_empty() || !history.efforts.is_empty();
            *history = Default::default();
        }
        let checkpoint = if changed { env.bytes() } else { current };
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
        ion_core::context::estimate_with_recent(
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

pub(super) fn recent_turns(records: &[Record], limit: u64) -> usize {
    if limit == 0 {
        return 0;
    }
    let settled = records
        .iter()
        .filter(|rec| matches!(rec.entry, Entry::TurnEnded { .. }))
        .count();
    let Some(end) = records
        .iter()
        .rposition(|rec| matches!(rec.entry, Entry::TurnEnded { .. }))
    else {
        return 0;
    };
    let mut n = 0;
    let mut bytes = 0u128;
    for rec in records[..=end].iter().rev() {
        match &rec.entry {
            Entry::TurnEnded { .. } => n += 1,
            Entry::TurnStarted { input, .. } => {
                bytes += message_bytes(input);
                if (bytes * 2).div_ceil(7) >= u128::from(limit) {
                    break;
                }
            }
            Entry::SteerAdmitted { input, .. } | Entry::AssistantCommitted { msg: input, .. } => {
                bytes += message_bytes(input)
            }
            Entry::ToolResult {
                model_view, images, ..
            } => {
                bytes += model_view.len() as u128;
                bytes += images
                    .iter()
                    .map(|img| img.data_b64.len() as u128)
                    .sum::<u128>();
            }
            _ => {}
        }
    }
    n.min(settled.saturating_sub(1))
}

fn message_bytes(msg: &Message) -> u128 {
    serde_json::to_vec(msg).map_or(0, |buf| buf.len() as u128)
}
