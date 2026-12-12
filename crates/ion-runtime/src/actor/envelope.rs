use std::{collections::BTreeMap, sync::Arc};

use ion_core::{Entry, JournalHead, Record, Seq};
use ion_wire::{ContextChange, ModelContext, ReplaySource, Request};
use ion_wire::{ToolPeriod, ToolSpec};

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
    tools: Option<Track<Arc<Loadout>>>,
    settings: Option<Settings>,
}

#[derive(Clone, PartialEq, Eq)]
struct Loadout {
    specs: BTreeMap<String, Arc<ToolSpec>>,
    nested: Vec<String>,
    disabled: Vec<String>,
}

impl Loadout {
    fn direct(&self) -> BTreeMap<&str, &ToolSpec> {
        self.specs
            .iter()
            .filter(|(name, _)| self.nested.binary_search(name).is_err())
            .map(|(name, spec)| (name.as_str(), spec.as_ref()))
            .collect()
    }
}

impl Track<Arc<Loadout>> {
    fn update(
        &mut self,
        removed: &[String],
        declared: &[ToolSpec],
        nested: &[String],
        disabled: &[String],
    ) {
        let prior = self
            .pending
            .as_ref()
            .or_else(|| self.periods.last().map(|(_, v)| v));
        let Some(prior) = prior else { return };
        if removed.is_empty()
            && declared.is_empty()
            && prior.nested == nested
            && prior.disabled == disabled
        {
            return;
        }
        let mut value = (**prior).clone();
        for name in removed {
            value.specs.remove(name);
        }
        for spec in declared {
            value
                .specs
                .insert(spec.name.clone(), Arc::new(spec.clone()));
        }
        value.disabled = disabled.to_vec();
        value.nested = nested.to_vec();
        self.pending = Some(Arc::new(value));
    }

    fn tools(&self, records: &[Record], ctx: &ModelContext) -> Vec<ToolPeriod> {
        if self.periods.is_empty() || !ctx.projects_tool_history() {
            return vec![];
        }
        let mut next: BTreeMap<_, _> = ctx
            .tools
            .iter()
            .filter(|t| !ctx.is_nested(&t.name))
            .map(|t| (t.name.as_str(), t))
            .collect();
        let mut disabled = &ctx.disabled;
        let past = ion_core::context::answer_periods(records, &ctx.source, &self.periods);
        let mut history = Vec::new();
        // Anthropic needs a real, initially active tool. Once anchored, the
        // timeline can remove every tool and subsequently offer them again.
        let mut past = past.as_slice();
        if ctx.source.api == Some(ion_wire::WireFormat::Anthropic) {
            while let [(_, v), rest @ ..] = past
                && v.specs.len() == v.nested.len() + v.disabled.len()
            {
                past = rest;
            }
        }
        for (through, value) in past.iter().rev() {
            let old = value.direct();
            if old != next || disabled != &value.disabled {
                history.push(ToolPeriod {
                    through: *through,
                    disabled: value.disabled.clone(),
                    added: next
                        .keys()
                        .filter(|name| !old.contains_key(**name))
                        .map(|name| name.to_string())
                        .collect(),
                    previous: old
                        .iter()
                        .filter(|(name, spec)| next.get(**name) != Some(*spec))
                        .map(|(_, spec)| (*spec).clone())
                        .collect(),
                });
            }
            next = old;
            disabled = &value.disabled;
        }
        history.reverse();
        history
    }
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
                    self.tools = ctx.inline_tools.then(|| {
                        Track::new(Arc::new(Loadout {
                            specs: ctx
                                .tools
                                .iter()
                                .map(|t| (t.name.clone(), Arc::new(t.clone())))
                                .collect(),
                            nested: ctx.nested.clone(),
                            disabled: ctx.disabled.clone(),
                        }))
                    });
                    self.settings = ctx.inline_settings.then(|| Settings {
                        systems: Track::new(ctx.system.clone()),
                        efforts: Track::new(ctx.effort),
                    });
                }
                ContextChange::Update {
                    disabled,
                    removed,
                    declared,
                    nested,
                    system,
                    effort,
                    ..
                } => {
                    if let Some(track) = &mut self.tools {
                        track.update(removed, declared, nested, disabled);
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
        let checkpoint = matches!(change, Some(ContextChange::Checkpoint(_)));
        let tools = match &self.tools {
            Some(track)
                if !checkpoint
                    && (change.is_some() || track.pending.is_some() || track.periods.len() > 1) =>
            {
                track.tools(records, &ctx)
            }
            _ => Vec::new(),
        };
        let mut req = ctx.request(head.session.0.clone(), tools);
        if let (Some(Settings { systems, efforts }), Some(history)) =
            (&self.settings, &mut req.settings_history)
            && !checkpoint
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
