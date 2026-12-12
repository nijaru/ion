use std::{cell::OnceCell, collections::BTreeMap, sync::Arc};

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
    periods: Vec<(usize, T)>,
}

impl<T: Clone + Eq> Track<T> {
    fn new(value: T) -> Self {
        Self {
            pending: Some(value),
            periods: Vec::new(),
        }
    }

    fn answer(&mut self, through: usize) {
        if let Some(value) = self.pending.take()
            && self.periods.last().is_none_or(|(_, last)| *last != value)
        {
            self.periods.push((through, value));
        } else if let Some((end, _)) = self.periods.last_mut() {
            *end = through;
        }
    }

    fn history(&self, offset: usize, current: &T) -> Vec<(usize, T)> {
        let past = match self.periods.split_last() {
            Some(((_, last), rest)) if last == current => rest,
            _ => &self.periods,
        };
        past.iter()
            .map(|(n, value)| (offset + n, value.clone()))
            .collect()
    }
}

#[derive(Default)]
pub(super) struct Timeline(Option<Checkpoint>);

struct Checkpoint {
    tools: Option<Track<Loadout>>,
    settings: Option<Settings>,
    source: ReplaySource,
    start: Seq,
    count: usize,
    offset: OnceCell<usize>,
}

impl Checkpoint {
    // Retained replies precede this checkpoint but cannot earn its settings.
    // Count them lazily so reopening never rescans a prefix per old checkpoint.
    fn offset(&self, records: &[Record]) -> usize {
        *self.offset.get_or_init(|| {
            records
                .iter()
                .take_while(|r| r.seq < self.start)
                .filter(|r| {
                    matches!(&r.entry, Entry::AssistantCommitted { msg, .. }
                    if ion_core::context::projects_answer(msg, &self.source))
                })
                .count()
        })
    }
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

impl Track<Loadout> {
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
        let mut value = prior.clone();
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
        self.pending = Some(value);
    }

    fn tools(&self, offset: usize, ctx: &ModelContext) -> Vec<ToolPeriod> {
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
        let mut history = Vec::new();
        // Anthropic needs a real, initially active tool. Once anchored, the
        // timeline can remove every tool and subsequently offer them again.
        let mut past = self.periods.as_slice();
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
                    through: offset + through,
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
                    self.0 = (ctx.inline_tools || ctx.inline_settings).then(|| Checkpoint {
                        source: ctx.source.clone(),
                        start: rec.seq,
                        count: 0,
                        offset: OnceCell::new(),
                        tools: ctx.inline_tools.then(|| {
                            Track::new(Loadout {
                                specs: ctx
                                    .tools
                                    .iter()
                                    .map(|t| (t.name.clone(), Arc::new(t.clone())))
                                    .collect(),
                                nested: ctx.nested.clone(),
                                disabled: ctx.disabled.clone(),
                            })
                        }),
                        settings: ctx.inline_settings.then(|| Settings {
                            systems: Track::new(ctx.system.clone()),
                            efforts: Track::new(ctx.effort),
                        }),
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
                    let Some(active) = &mut self.0 else { return };
                    if let Some(track) = &mut active.tools {
                        track.update(removed, declared, nested, disabled);
                    }
                    if let Some(settings) = &mut active.settings {
                        if let Some(system) = system {
                            settings.systems.pending = Some(system.clone());
                        }
                        settings.efforts.pending = Some(*effort);
                    }
                }
            },
            Entry::AssistantCommitted { msg, .. } => {
                let Some(active) = &mut self.0 else { return };
                if !ion_core::context::projects_answer(msg, &active.source) {
                    return;
                }
                active.count += 1;
                if let Some(track) = &mut active.tools {
                    track.answer(active.count);
                }
                if let Some(settings) = &mut active.settings {
                    settings.systems.answer(active.count);
                    settings.efforts.answer(active.count);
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
        let active = self
            .0
            .as_ref()
            .filter(|_| !matches!(change, Some(ContextChange::Checkpoint(_))));
        let tools = active
            .and_then(|a| {
                let track = a.tools.as_ref()?;
                (change.is_some() || track.pending.is_some() || track.periods.len() > 1)
                    .then(|| track.tools(a.offset(records), &ctx))
            })
            .unwrap_or_default();
        let mut req = ctx.request(head.session.0.clone(), tools);
        if let Some(active) = active
            && let Some(Settings { systems, efforts }) = &active.settings
            && let Some(history) = &mut req.settings_history
        {
            let offset = active.offset(records);
            history.systems = systems.history(offset, &req.system);
            history.efforts = efforts.history(offset, &req.effort);
        }
        Ok(Envelope {
            source,
            req,
            change,
        })
    }
}
