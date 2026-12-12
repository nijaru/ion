use ion_core::{Entry, JournalHead, Record, Seq};
use ion_wire::{ContextChange, ModelContext, ReplaySource, Request};

use crate::RuntimeError;

pub(super) struct Envelope {
    pub source: ReplaySource,
    pub req: Request,
    pub change: Option<ContextChange>,
}

impl Envelope {
    pub fn bytes(&self) -> usize {
        debug_assert!(self.req.messages.is_empty());
        serde_json::to_vec(&self.req).map_or(usize::MAX, |buf| buf.len() - 2)
    }
}

// A derived index, rebuilt by the same visitor on reopen and after commits.
// It stores only availability boundaries, never executable definitions.
#[derive(Default)]
pub(super) struct Timeline {
    disabled: Option<Vec<String>>,
    periods: Vec<(Seq, Vec<String>)>,
}

impl Timeline {
    pub fn apply(&mut self, rec: &Record) {
        match &rec.entry {
            Entry::ModelContext {
                change: Some(change),
                ..
            } => {
                if change.resets_declarations() {
                    self.periods.clear();
                }
                match change.as_ref() {
                    ContextChange::Checkpoint(ctx) => {
                        self.disabled = ctx.inline_tools.then(|| ctx.disabled.clone());
                    }
                    ContextChange::Update { disabled, .. } => {
                        if let Some(names) = &mut self.disabled {
                            names.clone_from(disabled);
                        }
                    }
                }
            }
            // Only a committed answer anchors an availability window in replay.
            Entry::AssistantCommitted { .. } => {
                if let Some(names) = &self.disabled {
                    if let Some((end, last)) = self.periods.last_mut()
                        && last == names
                    {
                        *end = rec.seq;
                    } else {
                        self.periods.push((rec.seq, names.clone()));
                    }
                }
            }
            Entry::Compaction { .. } => *self = Self::default(),
            _ => {}
        }
    }

    pub fn project(
        &self,
        head: &JournalHead,
        records: &[Record],
        desired: ModelContext,
    ) -> Result<Envelope, RuntimeError> {
        let (ctx, change) = desired
            .reconcile(head.model_context.as_deref())
            .ok_or_else(|| RuntimeError::InvalidConfig("inconsistent model context".into()))?;
        let source = ctx.source.clone();
        let history = if change
            .as_ref()
            .is_some_and(ContextChange::resets_declarations)
        {
            Vec::new()
        } else {
            // The final period is implicit in the current catalog.
            let periods = match self.periods.split_last() {
                Some(((_, names), rest)) if *names == ctx.disabled => rest,
                _ => &self.periods,
            };
            ion_core::context::tool_history(records, &source, periods)
        };
        let req = ctx.request(head.session.0.clone(), history);
        Ok(Envelope {
            source,
            req,
            change,
        })
    }
}
