use super::{Choice, MenuKind};
use crate::{PickerRow, TuiApp};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) struct Pick {
    id: String,
    effort: Option<ion_ai::Effort>,
    default_effort: Option<ion_ai::Effort>,
    pub(in crate::app) save: bool,
    pinned: bool,
    saved_fast: bool,
    fast: Option<bool>,
}

pub(super) fn model_save(save: bool, pinned: bool) -> crate::ModelSave {
    match (save, pinned) {
        (false, _) => crate::ModelSave::Remember,
        (true, true) => crate::ModelSave::Unpin,
        (true, false) => crate::ModelSave::Pin,
    }
}

impl Pick {
    pub(in crate::app) fn enter_label(&self) -> &'static str {
        if self.fast.is_none() {
            "next"
        } else if self.save {
            if self.pinned { "unpin" } else { "pin" }
        } else {
            "select"
        }
    }

    pub(in crate::app) fn save_label(&self) -> &'static str {
        if self.pinned {
            "unpin default"
        } else {
            "pin default"
        }
    }

    pub(in crate::app) fn lines(&self, kind: MenuKind, room: u16, max_lines: usize) -> Vec<String> {
        use crate::display::{clip, width};
        if max_lines == 0 || room == 0 {
            return Vec::new();
        }
        let short_id = self
            .id
            .split_once('/')
            .map_or(self.id.as_str(), |(_, model)| model);
        let fit_with_suffix = |suffix: &str| {
            let full = format!("{}{suffix}", self.id);
            if width(&full, room) <= usize::from(room) {
                return full;
            }
            let compact = format!("{short_id}{suffix}");
            if width(&compact, room) <= usize::from(room) {
                return compact;
            }
            let suffix_w = width(suffix, room);
            let left_room = usize::from(room).saturating_sub(suffix_w);
            if left_room >= 8 {
                format!(
                    "{}{suffix}",
                    super::super::model_list::elide_model(short_id, left_room as u16)
                )
            } else {
                clip(suffix.trim_start_matches(" · "), room)
            }
        };
        let identity = if kind == MenuKind::Thinking {
            fit_with_suffix("")
        } else {
            let effort = match (self.effort, self.default_effort) {
                (None, Some(level)) => format!("default ({})", super::effort(Some(level))),
                _ => super::effort(self.effort).to_owned(),
            };
            fit_with_suffix(&format!(" · {effort}"))
        };
        if !self.save {
            return vec![identity];
        }
        let policy = self.save_label();
        let combined = format!("{identity} · {policy}");
        if width(&combined, room) <= usize::from(room) {
            return vec![combined];
        }
        if max_lines > 1 {
            return vec![identity, clip(policy, room)];
        }
        vec![fit_with_suffix(&format!(" · {policy}"))]
    }

    fn row(self, label: impl Into<String>) -> PickerRow<Choice> {
        PickerRow {
            id: Choice::Pick(self),
            label: label.into(),
            available: true,
        }
    }
}

impl super::Menu {
    pub(in crate::app) fn staged(&self) -> Option<&Pick> {
        match &self.picker.selected()?.id {
            Choice::Pick(pick) => Some(pick),
            _ => None,
        }
    }

    pub(super) fn filter_provider(&mut self, provider: Option<String>) {
        // The explicit filter replaces a known namespace, not a vendor path
        // inside a model ID. Keep the original search text and effort suffix.
        if resolve(&self.all_rows, &self.query).provider.is_some()
            && let Some((_, model)) = self.query.split_once('/')
        {
            self.query = model.to_owned();
        } else if self.models.filter == provider {
            return;
        }
        self.models.filter = provider;
        self.query_changed();
    }

    pub(super) fn model_source(&self) -> &[PickerRow<Choice>] {
        // A provider filter is an explicit search, even before typing. Its
        // catalog may be entirely offline until the user signs in.
        if self.models.filter.is_none() && self.query.trim().is_empty() {
            &self.all_rows[..self.browse_len]
        } else {
            &self.all_rows
        }
    }

    fn provider_options(&self) -> Vec<Option<&str>> {
        let providers = self.providers().collect::<std::collections::BTreeSet<_>>();
        std::iter::once(None)
            .chain(providers.into_iter().map(Some))
            .collect()
    }

    pub(in crate::app) fn multiple_providers(&self) -> bool {
        let mut providers = self.providers();
        providers
            .next()
            .is_some_and(|first| providers.any(|p| p != first))
    }

    fn has_filter_provider(&self) -> bool {
        self.models
            .filter
            .as_ref()
            .is_some_and(|id| self.providers().any(|p| p == id))
    }

    fn providers(&self) -> impl Iterator<Item = &str> {
        self.model_source().iter().filter_map(|r| match &r.id {
            Choice::Model(id) => id.split_once('/').map(|(p, _)| p),
            _ => None,
        })
    }
}

impl TuiApp {
    pub(super) fn choose_model_provider(&mut self) {
        let Some(menu) = self.menu.as_ref() else {
            return;
        };
        let rows = menu
            .provider_options()
            .into_iter()
            .map(|provider| PickerRow {
                label: provider.unwrap_or("All providers").to_owned(),
                id: Choice::ModelProvider(provider.map(str::to_owned)),
                available: true,
            })
            .collect();
        self.stage(
            MenuKind::ModelProvider,
            rows,
            Some(Choice::ModelProvider(menu.models.filter.clone())),
        );
    }

    fn stage(&mut self, kind: MenuKind, rows: Vec<PickerRow<Choice>>, active: Option<Choice>) {
        let parent = self.menu.take().map(|mut menu| {
            // Returning from a staged picker stays on Surface::Picker; invalidate
            // the parked parent now so Esc never restores a stale acknowledgement.
            menu.picker.invalidate_paint();
            Box::new(menu)
        });
        self.open_menu(kind, rows, active);
        if let Some(menu) = &mut self.menu {
            menu.parent = parent;
        }
    }

    pub(super) fn model_options(
        &mut self,
        id: String,
        effort: Option<ion_ai::Effort>,
        pinned: bool,
    ) {
        let Some(menu) = self.menu.as_ref() else {
            return;
        };
        let Some(facts) = menu.models.facts.get(&id) else {
            return;
        };
        let default_effort = facts.controls.and_then(|m| m.effective_default());
        let pick = Pick {
            id: id.clone(),
            effort,
            default_effort,
            pinned,
            saved_fast: facts.controls.is_some_and(|m| m.fast),
            save: false,
            fast: (!facts.priority).then_some(false),
        };
        if let Some(meta) = facts.controls.filter(|m| m.levels().count() > 1) {
            // Default is the initial cursor for a new route, not an active setting.
            let active = (menu.active.as_ref() == Some(&Choice::Model(id))).then(|| {
                Choice::Pick(Pick {
                    effort: self.session.settings.as_ref().and_then(|s| s.effort),
                    ..pick.clone()
                })
            });
            let default_label = match default_effort {
                Some(level) => format!("default ({})", super::effort(Some(level))),
                None => "default".into(),
            };
            let rows = meta
                .thinking_choices()
                .map(|level| {
                    let label = match level {
                        None => default_label.clone(),
                        Some(_) => super::effort(level).into(),
                    };
                    Pick {
                        effort: level,
                        ..pick.clone()
                    }
                    .row(label)
                })
                .collect();
            self.stage(MenuKind::Thinking, rows, active);
            if effort.is_some()
                && let Some(menu) = &mut self.menu
            {
                menu.filter(Some(Choice::Pick(pick)));
            }
        } else if facts.priority {
            self.finish_pick(pick);
        }
    }

    pub(super) fn finish_pick(&mut self, pick: Pick) {
        if let Some(fast) = pick.fast {
            self.menu = None;
            self.actions.push_back(super::Action::Model {
                id: pick.id,
                effort: pick.effort,
                save: model_save(pick.save, pick.pinned),
                fast: Some(fast),
            });
            return;
        }
        let current = self.current_model() == Some(Choice::Model(pick.id.clone()));
        let active = (current || pick.saved_fast).then(|| {
            Choice::Pick(Pick {
                fast: Some(if current {
                    self.session.meta.fast
                } else {
                    pick.saved_fast
                }),
                ..pick.clone()
            })
        });
        let rows = [
            (false, "standard", "normal usage"),
            (true, "fast", "increased usage"),
        ]
        .into_iter()
        .map(|(fast, name, usage)| {
            Pick {
                fast: Some(fast),
                ..pick.clone()
            }
            .row(format!("{name:<8}  {usage}"))
        })
        .collect();
        self.stage(MenuKind::Speed, rows, active);
    }

    pub(in crate::app) fn browse_provider(&mut self, provider: String) {
        self.start_models("");
        if let Some(menu) = &mut self.menu {
            menu.models.filter = Some(provider);
        }
    }

    pub(in crate::app) fn start_models(&mut self, query: &str) {
        let active = self.current_model();
        self.status = None;
        self.open_menu(MenuKind::Model, Vec::new(), active);
        if let Some(menu) = &mut self.menu {
            menu.paste(query);
        }
    }

    pub(in crate::app) fn current_model(&self) -> Option<Choice> {
        self.session
            .settings
            .as_ref()
            .filter(|s| !ion_harness::routes::is_unconfigured(&s.model))
            .map(|s| Choice::Model(format!("{}/{}", s.model.provider.0, s.model.model.0)))
    }

    pub(in crate::app) fn models_request(&self) -> Option<u64> {
        self.menu
            .as_ref()
            .filter(|menu| match menu.kind {
                MenuKind::Model => menu.loading || menu.restore_models,
                MenuKind::Scoped => menu.loading,
                _ => false,
            })
            .map(|menu| menu.token)
    }

    pub(in crate::app) fn load_models(
        &mut self,
        token: u64,
        host: &impl crate::TuiHost,
        refresh: Option<Result<(), String>>,
    ) {
        if self.models_request() != Some(token) {
            return;
        }
        if let Some(menu) = self.menu.as_mut().filter(|m| m.kind == MenuKind::Scoped) {
            // The editor opens with a cached draft; discovery must not re-read its saved baseline.
            if let Some(result) = refresh {
                menu.refresh_scope(host, result);
                self.scheduler.immediate();
            }
        } else {
            self.model_rows(host, token, self.model_routes(host), refresh);
        }
    }

    pub(in crate::app) fn model_routes(
        &self,
        host: &impl crate::TuiHost,
    ) -> Result<crate::ModelCatalog, String> {
        let mut catalog = host.models()?;
        let rows = &mut catalog.rows;
        if let Some(Choice::Model(id)) = self.current_model()
            && !rows.iter().chain(&catalog.offline).any(|r| r.id == id)
        {
            rows.push(PickerRow {
                label: id.clone(),
                id,
                available: false,
            });
        }
        Ok(catalog)
    }

    fn model_rows(
        &mut self,
        host: &impl crate::TuiHost,
        token: u64,
        rows: Result<crate::ModelCatalog, String>,
        refresh: Option<Result<(), String>>,
    ) {
        if self.models_request() != Some(token) {
            return;
        }
        let rows = rows.and_then(|catalog| {
            let saved = host.saved_models()?;
            let patterns = self.cycling(host, &saved);
            let scoped = if patterns.is_empty() {
                Vec::new()
            } else {
                host.cycle_order(catalog.rows.clone(), patterns)
            };
            // Discovery can omit saved IDs. Edit the literal list, not its visible subset.
            let editable = host.cli_models().is_empty()
                && patterns == saved
                && saved.iter().all(|id| id.contains('/') && !id.contains('*'));
            Ok((catalog, scoped, editable.then_some(saved)))
        });
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        self.scheduler.immediate();
        let restore = std::mem::take(&mut menu.restore_models);
        let (mut snapshot, mut scoped, favorites) = match rows {
            Ok(rows) => rows,
            Err(err) => {
                self.menu = None;
                self.warning = Some(format!("Could not load models: {err}"));
                self.update_complete();
                return;
            }
        };
        menu.loading = !restore && refresh.is_none();
        menu.warning = refresh.and_then(Result::err);
        // Cycle order can include placeholders for unresolved patterns. Only
        // promote real catalog rows into the favorites prefix.
        let catalog_ids: std::collections::HashSet<_> =
            snapshot.rows.iter().map(|r| &r.id).collect();
        let mut seen = std::collections::HashSet::new();
        scoped.retain(|r| catalog_ids.contains(&r.id) && seen.insert(r.id.clone()));
        snapshot.rows.retain(|r| seen.insert(r.id.clone()));
        snapshot.offline.retain(|r| seen.insert(r.id.clone()));
        menu.models.promoted = scoped.len();
        let browse_len = scoped.len() + snapshot.rows.len();
        let default = host.default_model().map(Choice::Model);
        let (rest, facts) = catalog(snapshot, menu.active.as_ref(), default.as_ref());
        let mut rows = Choice::rows(scoped, Choice::Model);
        rows.extend(rest);
        menu.favorites = favorites;
        menu.default_model = default;
        menu.models.facts = facts;
        if rows != menu.all_rows || menu.browse_len != browse_len {
            let selected = menu
                .picker
                .selected()
                .filter(|_| menu.models.navigated || !menu.query.trim().is_empty())
                .map(|row| row.id.clone());
            // Only a catalog refresh can remove a provider. Don't silently
            // fall back to unrelated models while the first results load.
            let known = menu.has_filter_provider();
            menu.browse_len = browse_len;
            menu.all_rows = rows;
            if known && !menu.has_filter_provider() {
                menu.models.filter = None;
            }
            if let Some(id) = selected {
                menu.filter(Some(id));
            } else {
                menu.query_changed();
            }
        } else {
            // Discovery can fill in context windows without changing any IDs.
            menu.models.measure_rows(menu.picker.rows());
        }
    }
}

pub(in crate::app) fn catalog(
    crate::ModelCatalog {
        mut rows,
        offline,
        facts,
    }: crate::ModelCatalog,
    active: Option<&Choice>,
    default: Option<&Choice>,
) -> (Vec<PickerRow<Choice>>, super::super::model_list::Facts) {
    let browse = rows.len();
    rows.extend(offline);
    // Offline entries participate in search, but not in unfiltered browsing.
    let (ready, offline) = rows.split_at_mut(browse);
    for group in [ready, offline] {
        sort_models(group, active, default, &facts);
    }
    (Choice::rows(rows, Choice::Model), facts)
}

fn sort_models(
    rows: &mut [PickerRow<String>],
    active: Option<&Choice>,
    default: Option<&Choice>,
    facts: &super::super::model_list::Facts,
) {
    fn provider(id: &str) -> &str {
        id.split_once('/').map_or(id, |(p, _)| p)
    }
    fn preferred(choice: Option<&Choice>) -> Option<&str> {
        match choice {
            Some(Choice::Model(id)) => Some(provider(id)),
            _ => None,
        }
    }
    let active = preferred(active);
    let default = preferred(default);
    let key = |row: &PickerRow<String>| {
        let p = Some(provider(&row.id));
        (!row.available, active != p, default != p)
    };
    rows.sort_by(|a, b| {
        key(a)
            .cmp(&key(b))
            .then_with(|| crate::models::compare(&a.id, &b.id, facts))
    });
}

mod search;
pub(in crate::app) use search::{rank_in, ranked, resolve};

#[cfg(test)]
mod tests;
