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
struct Track<T> {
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
pub(super) struct Timeline {
    tools: Option<Track<Vec<String>>>,
    settings: Option<Settings>,
}

struct Settings {
    systems: Track<Vec<String>>,
    efforts: Track<Option<ion_wire::Effort>>,
}

impl Timeline {
    pub fn apply(&mut self, rec: &Record) {
        match &rec.entry {
            Entry::ModelContext {
                change: Some(change),
                ..
            } => match change.as_ref() {
                ContextChange::Checkpoint(ctx) => {
                    self.tools = ctx.inline_tools.then(|| Track::new(ctx.disabled.clone()));
                    self.settings = ctx.inline_settings.then(|| Settings {
                        systems: Track::new(ctx.system.clone()),
                        efforts: Track::new(ctx.effort),
                    });
                }
                ContextChange::Update {
                    disabled,
                    system,
                    effort,
                    ..
                } => {
                    if let Some(track) = &mut self.tools {
                        if change.resets_declarations() {
                            track.periods.clear();
                        }
                        track.pending = Some(disabled.clone());
                    }
                    if let Some(settings) = &mut self.settings {
                        if let Some(system) = system {
                            settings.systems.pending = Some(system.clone());
                        }
                        settings.efforts.pending = Some(*effort);
                    }
                }
            },
            Entry::AssistantCommitted { .. } => {
                if let Some(track) = &mut self.tools {
                    track.answer(rec.seq);
                }
                if let Some(settings) = &mut self.settings {
                    settings.systems.answer(rec.seq);
                    settings.efforts.answer(rec.seq);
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
        let tools = match &self.tools {
            Some(track)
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
        if let (Some(Settings { systems, efforts }), Some(history)) =
            (&self.settings, &mut req.settings_history)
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
