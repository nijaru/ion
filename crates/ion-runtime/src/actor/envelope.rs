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

// An attempted change only earns a replay boundary with a committed answer.
pub(super) struct Track<T> {
    pending: Option<T>,
    periods: Vec<(Seq, T)>,
}

impl<T: Clone + Eq> Track<T> {
    fn new(value: T) -> Self {
        Self {
            pending: Some(value),
            periods: Vec::new(),
        }
    }

    fn answer(&mut self, seq: Seq) {
        if let Some(value) = self.pending.take()
            && self.periods.last().is_none_or(|(_, last)| *last != value)
        {
            self.periods.push((seq, value));
        } else if let Some((end, _)) = self.periods.last_mut() {
            *end = seq;
        }
    }

    fn history(&self, records: &[Record], source: &ReplaySource, current: &T) -> Vec<(usize, T)> {
        let past = match self.periods.split_last() {
            Some(((_, last), rest)) if last == current => rest,
            _ => &self.periods,
        };
        ion_core::context::answer_periods(records, source, past)
    }
}

#[derive(Default)]
pub(super) enum Timeline {
    #[default]
    Plain,
    Tools(Track<Vec<String>>),
    Settings {
        systems: Track<Vec<String>>,
        efforts: Track<Option<ion_wire::Effort>>,
    },
}

impl Timeline {
    pub fn apply(&mut self, rec: &Record) {
        match &rec.entry {
            Entry::ModelContext {
                change: Some(change),
                ..
            } => match change.as_ref() {
                ContextChange::Checkpoint(ctx) => {
                    *self = if ctx.inline_tools {
                        Self::Tools(Track::new(ctx.disabled.clone()))
                    } else if ctx.inline_settings {
                        Self::Settings {
                            systems: Track::new(ctx.system.clone()),
                            efforts: Track::new(ctx.effort),
                        }
                    } else {
                        Self::Plain
                    };
                }
                ContextChange::Update {
                    disabled,
                    system,
                    effort,
                    ..
                } => match self {
                    Self::Tools(track) => {
                        if change.resets_declarations() {
                            track.periods.clear();
                        }
                        track.pending = Some(disabled.clone());
                    }
                    Self::Settings { systems, efforts } => {
                        if let Some(system) = system {
                            systems.pending = Some(system.clone());
                        }
                        efforts.pending = Some(*effort);
                    }
                    Self::Plain => {}
                },
            },
            Entry::AssistantCommitted { .. } => match self {
                Self::Tools(track) => track.answer(rec.seq),
                Self::Settings { systems, efforts } => {
                    systems.answer(rec.seq);
                    efforts.answer(rec.seq);
                }
                Self::Plain => {}
            },
            Entry::Compaction { .. } => *self = Self::Plain,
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
        let tools = match self {
            Self::Tools(track)
                if !change
                    .as_ref()
                    .is_some_and(ContextChange::resets_declarations) =>
            {
                track
                    .history(records, &source, &ctx.disabled)
                    .into_iter()
                    .map(|(through, disabled)| ion_wire::ToolPeriod { through, disabled })
                    .collect()
            }
            _ => Vec::new(),
        };
        let mut req = ctx.request(head.session.0.clone(), tools);
        if let (Self::Settings { systems, efforts }, Some(history)) =
            (self, &mut req.response_history)
            && !matches!(change, Some(ContextChange::Checkpoint(_)))
        {
            history.systems = systems.history(records, &source, &req.system);
            history.efforts = efforts.history(records, &source, &req.effort);
        }
        Ok(Envelope {
            source,
            req,
            change,
        })
    }
}
