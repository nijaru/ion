use std::{cell::OnceCell, collections::BTreeMap, sync::Arc};

use ion_ai::{ContextChange, ModelContext, ReplaySource, Request};
use ion_ai::{ToolPeriod, ToolSpec, WireFormat};
use ion_session::{Entry, JournalHead, Record, Seq};

pub struct Envelope {
    pub source: ReplaySource,
    pub req: Request,
    pub change: Option<ContextChange>,
    history: Option<(Arc<History>, Arc<ModelContext>)>,
    native: bool,
}

impl Envelope {
    pub fn enable_native(&mut self, records: &[Record]) {
        // A split can remove the only inline change that disqualified a window.
        self.native = true;
        self.req.native_summary = super::native_summary(records, &self.source, &self.req);
    }

    pub(super) fn rebase(&mut self, records: &[Record], answers: &[Seq]) -> Option<usize> {
        let Some((timeline, previous)) = &self.history else {
            return Some(self.bytes());
        };
        let ctx = match &self.change {
            Some(change) => change.apply(Some(previous))?,
            None => (**previous).clone(),
        };
        let active = timeline.rebuild(answers.iter().copied());
        self.req = active.request(ctx, self.req.session_id.clone()?, self.change.is_some());
        if self.native {
            self.enable_native(records);
        }
        Some(self.bytes())
    }

    /// Size a reset request, retaining the original native input only when
    /// there are no inline changes to move across the cut.
    #[cfg(feature = "native")]
    pub(crate) fn checkpoint(mut self) -> (ReplaySource, usize, Option<Request>) {
        let previous = self.req.native_summary.take();
        let changed = self.req.reset_history(self.source.api);
        let bytes = self.bytes();
        self.req.native_summary = previous;
        let eligible = self.native
            && !changed
            && (self.source.api != Some(WireFormat::Responses)
                || self.req.inactive_tools.is_empty());
        (self.source, bytes, eligible.then_some(self.req))
    }

    pub fn bytes(&self) -> usize {
        debug_assert!(self.req.messages.is_empty());
        let bytes = ion_ai::json_len(&self.req).map_or(usize::MAX, |n| n - 2);
        // The opaque window is deliberately not part of serialized requests.
        // Charge it in addition to the portable view for a conservative estimate.
        match &self.req.native_summary {
            Some(ion_ai::NativeSummary::Window(w)) => bytes.saturating_add(w.bytes()),
            _ => bytes,
        }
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

impl Track<Option<ion_ai::Effort>> {
    // Neither API can restore the default inline. Anthropic also requires
    // adaptive thinking to be enabled at the start of the request.
    fn needs_reset(&self, api: Option<WireFormat>, next: Option<ion_ai::Effort>) -> bool {
        self.periods.last().is_some_and(|(_, last)| {
            let adaptive = |level| !matches!(level, None | Some(ion_ai::Effort::Off));
            last.is_some() && next.is_none()
                || api == Some(WireFormat::Anthropic) && adaptive(*last) != adaptive(next)
        })
    }
}

#[derive(Default)]
pub struct Timeline {
    history: Option<Arc<History>>,
    active: OnceCell<Checkpoint>,
}

#[derive(Clone)]
struct History {
    // The context index deliberately omits catalog payloads. Keep only changes
    // since the last inline checkpoint so a split can re-earn their boundaries.
    start: Seq,
    initial: ModelContext,
    changes: Vec<(Seq, ContextChange)>,
}

struct Checkpoint {
    tools: Option<Tools>,
    settings: Option<Settings>,
    source: ReplaySource,
    count: usize,
    offset: usize,
}

enum Delta {
    Unchanged,
    Reset,
    Append(ToolPeriod),
}

struct Tools {
    last: Loadout,
    pending: Option<Loadout>,
    history: Vec<ToolPeriod>,
}

#[derive(Clone)]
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

impl Tools {
    fn update(
        &mut self,
        removed: &[String],
        declared: &[ToolSpec],
        nested: &[String],
        disabled: &[String],
    ) {
        let prior = self.pending.as_ref().unwrap_or(&self.last);
        if removed.is_empty()
            && declared.is_empty()
            && prior.nested == nested
            && prior.disabled == disabled
        {
            return;
        }
        let value = self.pending.get_or_insert_with(|| self.last.clone());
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
    }

    fn delta(
        &self,
        through: usize,
        api: Option<WireFormat>,
        next: BTreeMap<&str, &ToolSpec>,
        disabled: &[String],
    ) -> Delta {
        let responses = api == Some(WireFormat::Responses);
        if responses && !disabled.is_empty() {
            return Delta::Reset;
        }
        let last = &self.last;
        // Anthropic needs an active initial declaration, but a later update
        // may remove every tool without discarding the original prefix.
        if through == 0
            || (api == Some(WireFormat::Anthropic)
                && self.history.is_empty()
                && last.specs.len() == last.nested.len() + last.disabled.len())
        {
            return Delta::Unchanged;
        }
        let mut previous = Vec::new();
        for (name, spec) in &last.specs {
            if last.nested.binary_search(name).is_ok() {
                continue;
            }
            let new = next.get(name.as_str()).copied();
            if new == Some(spec.as_ref()) {
                continue;
            }
            // Responses can replace only names introduced inline, never
            // remove a name or redefine a top-level declaration.
            if responses
                && (new.is_none()
                    || !self
                        .history
                        .iter()
                        .any(|p| p.added.binary_search(name).is_ok()))
            {
                return Delta::Reset;
            }
            previous.push((**spec).clone());
        }
        let added: Vec<_> = next
            .values()
            .filter(|t| {
                !last.specs.contains_key(&t.name) || last.nested.binary_search(&t.name).is_ok()
            })
            .map(|t| t.name.clone())
            .collect();
        if previous.is_empty() && added.is_empty() && (responses || disabled == last.disabled) {
            return Delta::Unchanged;
        }
        Delta::Append(ToolPeriod {
            through,
            disabled: last.disabled.clone(),
            added,
            previous,
        })
    }

    fn answer(&mut self, through: usize, api: Option<WireFormat>) {
        let Some(next) = self.pending.take() else {
            return;
        };
        match self.delta(through, api, next.direct(), &next.disabled) {
            Delta::Unchanged => {}
            Delta::Reset => self.history.clear(),
            Delta::Append(period) => self.history.push(period),
        }
        self.last = next;
    }

    fn project(
        &self,
        ctx: &ModelContext,
        changed: bool,
        through: usize,
        offset: usize,
    ) -> Vec<ToolPeriod> {
        let mut append = None;
        if through > 0 && (changed || self.pending.is_some()) {
            let next = ctx
                .tools
                .iter()
                .filter(|t| !ctx.is_nested(&t.name))
                .map(|t| (t.name.as_str(), t))
                .collect();
            match self.delta(through, ctx.source.api, next, &ctx.disabled) {
                Delta::Unchanged => {}
                Delta::Reset => return vec![],
                Delta::Append(period) => append = Some(period),
            }
        }
        let mut history = Vec::with_capacity(self.history.len() + usize::from(append.is_some()));
        history.extend_from_slice(&self.history);
        history.extend(append);
        if offset != 0 {
            for period in &mut history {
                period.through += offset;
            }
        }
        history
    }
}

struct Settings {
    systems: Track<Vec<String>>,
    efforts: Track<Option<ion_ai::Effort>>,
}

impl Timeline {
    pub fn apply(&mut self, rec: &Record) {
        match &rec.entry {
            Entry::ModelContext {
                change: Some(change),
                ..
            } => match change.as_ref() {
                ContextChange::Checkpoint(ctx) => {
                    self.active.take();
                    self.history = (ctx.inline_tools || ctx.inline_settings).then(|| {
                        Arc::new(History {
                            start: rec.seq,
                            initial: ctx.clone(),
                            changes: Vec::new(),
                        })
                    });
                }
                ContextChange::Update { .. } => {
                    let Some(history) = &mut self.history else {
                        return;
                    };
                    if let Some(active) = self.active.get_mut() {
                        active.update(change);
                    }
                    Arc::make_mut(history)
                        .changes
                        .push((rec.seq, (**change).clone()));
                }
            },
            Entry::AssistantCommitted { msg, .. } => {
                if let Some(active) = self.active.get_mut()
                    && ion_session::context::projects_answer(msg, &active.source)
                {
                    active.answer();
                }
            }
            Entry::ContextPruned { .. } => {
                self.active.take();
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
    ) -> Option<Envelope> {
        let (ctx, change) = desired.reconcile(head.model_context.as_deref())?;
        let source = ctx.source.clone();
        let history = self
            .history
            .as_ref()
            .filter(|_| !matches!(change, Some(ContextChange::Checkpoint(_))))
            .cloned()
            .zip(head.model_context.clone());
        let session = head.session.0.clone();
        let req = match &history {
            Some((h, _)) => {
                let active = self.active.get_or_init(|| {
                    h.rebuild(ion_session::context::replay_answers(records, &source))
                });
                active.request(ctx, session, change.is_some())
            }
            None => ctx.request(session, Vec::new()),
        };
        Some(Envelope {
            source,
            req,
            change,
            history,
            native: false,
        })
    }
}

impl History {
    fn rebuild(&self, answers: impl Iterator<Item = Seq>) -> Checkpoint {
        let ctx = &self.initial;
        let mut active = Checkpoint {
            source: ctx.source.clone(),
            count: 0,
            offset: 0,
            tools: ctx.inline_tools.then(|| Tools {
                last: Loadout {
                    specs: ctx
                        .tools
                        .iter()
                        .map(|t| (t.name.clone(), Arc::new(t.clone())))
                        .collect(),
                    nested: ctx.nested.clone(),
                    disabled: ctx.disabled.clone(),
                },
                pending: None,
                history: Vec::new(),
            }),
            settings: ctx.inline_settings.then(|| Settings {
                systems: Track::new(ctx.system.clone()),
                efforts: Track::new(ctx.effort),
            }),
        };
        let mut changes = self.changes.iter().peekable();
        for seq in answers {
            // Retained replies precede this checkpoint but cannot earn its settings.
            if seq < self.start {
                active.offset += 1;
                continue;
            }
            while let Some((_, change)) = changes.next_if(|(at, _)| *at < seq) {
                active.update(change);
            }
            active.answer();
        }
        for (_, change) in changes {
            active.update(change);
        }
        active
    }
}

impl Checkpoint {
    fn update(&mut self, change: &ContextChange) {
        if let ContextChange::Update {
            disabled,
            removed,
            declared,
            nested,
            system,
            effort,
            ..
        } = change
        {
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
    }

    fn answer(&mut self) {
        if let Some(tools) = &mut self.tools {
            tools.answer(self.count, self.source.api);
        }
        self.count += 1;
        if let Some(settings) = &mut self.settings {
            settings.systems.answer(self.count);
            let efforts = &mut settings.efforts;
            if let Some(next) = efforts.pending
                && efforts.needs_reset(self.source.api, next)
            {
                efforts.periods.clear();
            }
            efforts.answer(self.count);
        }
    }

    fn request(&self, ctx: ModelContext, session: String, changed: bool) -> Request {
        let tools = self.tools.as_ref().map_or_else(Vec::new, |tools| {
            tools.project(&ctx, changed, self.count, self.offset)
        });
        let mut req = ctx.request(session, tools);
        if let Some(Settings { systems, efforts }) = &self.settings
            && let Some(history) = &mut req.settings_history
        {
            history.systems = systems.history(self.offset, &req.system);
            if !efforts.needs_reset(self.source.api, req.effort) {
                history.efforts = efforts.history(self.offset, &req.effort);
            }
        }
        req
    }
}
