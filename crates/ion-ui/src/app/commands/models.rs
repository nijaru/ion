use super::{Choice, MenuKind};
use crate::{PickerRow, TuiApp};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) struct Pick {
    id: String,
    effort: Option<ion_ai::Effort>,
    default_effort: Option<ion_ai::Effort>,
    pub(super) save: bool,
    fast: Option<bool>,
}

impl Pick {
    pub(in crate::app) fn enter_label(&self) -> &'static str {
        if self.fast.is_none() {
            "next"
        } else if self.save {
            "save"
        } else {
            "select"
        }
    }

    pub(in crate::app) fn save_label(&self) -> &'static str {
        if self.effort.is_some() {
            "save model + effort"
        } else {
            "save model"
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
        if kind == MenuKind::Thinking {
            if !self.save {
                return vec![fit_with_suffix("")];
            }
            let suffix = " · save default";
            if max_lines > 1 && width(&format!("{short_id}{suffix}"), room) > usize::from(room) {
                return vec![fit_with_suffix(""), clip("Save default", room)];
            }
            return vec![fit_with_suffix(suffix)];
        }
        let effort_label = match (self.effort, self.default_effort) {
            (Some(level), _) => super::effort(Some(level)).to_owned(),
            (None, Some(level)) => format!("default ({})", super::effort(Some(level))),
            (None, None) => "default".into(),
        };
        let save_clause = if self.save { self.save_label() } else { "" };
        let one_line = if save_clause.is_empty() {
            format!("{} · {effort_label} · speed not saved", self.id)
        } else {
            format!(
                "{} · {effort_label} · {save_clause} · speed not saved",
                self.id
            )
        };
        if width(&one_line, room) <= usize::from(room) {
            return vec![one_line];
        }
        let identity = fit_with_suffix(&format!(" · {effort_label}"));
        let policy = if save_clause.is_empty() {
            "Speed not saved".to_owned()
        } else {
            let long = format!("{save_clause} · speed not saved");
            if width(&long, room) <= usize::from(room) {
                long
            } else {
                long.replace(" + ", "+")
            }
        };
        if max_lines > 1 {
            return vec![identity, clip(&policy, room)];
        }
        // Single-line constrained height: keep persistence & speed notice ahead of model length.
        let suffix = format!(" · {policy}");
        vec![fit_with_suffix(&suffix)]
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

    pub(super) fn model_source(&self) -> &[PickerRow<Choice>] {
        if let Some(scoped) = self
            .scoped_rows
            .as_deref()
            .filter(|_| !self.show_all_models)
        {
            scoped
        } else if self.query.trim().is_empty() {
            &self.all_rows[..self.browse_len]
        } else {
            &self.all_rows
        }
    }

    pub(super) fn providers(&self) -> impl Iterator<Item = &str> {
        self.model_source().iter().filter_map(|r| match &r.id {
            Choice::Model(id) => id.split_once('/').map(|(p, _)| p),
            _ => None,
        })
    }

    pub(super) fn cycle_provider(&mut self, reverse: bool) {
        let providers: std::collections::BTreeSet<_> = self.providers().collect();
        if providers.len() < 2 {
            if self.models.filter.take().is_some() {
                let selected = self.picker.selected().map(|row| row.id.clone());
                self.filter(selected);
            }
            return;
        }
        let tabs: Vec<_> = std::iter::once(None)
            .chain(providers.into_iter().map(Some))
            .collect();
        let at = tabs
            .iter()
            .position(|p| *p == self.models.filter.as_deref())
            .unwrap_or(0);
        let next = if reverse { at + tabs.len() - 1 } else { at + 1 };
        self.models.filter = tabs[next % tabs.len()].map(str::to_owned);
        self.query_changed();
    }
}

impl TuiApp {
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

    pub(super) fn pick_model(&mut self, id: String, effort: Option<ion_ai::Effort>, save: bool) {
        let Some(menu) = self.menu.as_ref() else {
            return;
        };
        let facts = menu.models.facts.get(&id);
        let default_effort = facts
            .and_then(|f| f.controls)
            .and_then(|m| m.default_effort);
        let pick = Pick {
            id: id.clone(),
            effort,
            default_effort,
            save,
            fast: (!facts.is_some_and(|f| f.priority)).then_some(false),
        };
        if effort.is_none()
            && let Some(meta) = facts.and_then(|f| f.controls)
            && meta.levels().count() > 1
        {
            // Default is the initial cursor for a new route, not an active setting.
            let active = (menu.active.as_ref() == Some(&Choice::Model(id))).then(|| {
                Choice::Pick(Pick {
                    effort: self.session.settings.as_ref().and_then(|s| s.effort),
                    ..pick.clone()
                })
            });
            let default_label = match meta.default_effort {
                Some(level) => format!("Default ({})", super::effort(Some(level))),
                None => "Default".into(),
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
        } else {
            self.finish_pick(pick);
        }
    }

    pub(super) fn finish_pick(&mut self, pick: Pick) {
        if let Some(fast) = pick.fast {
            self.menu = None;
            self.actions.push_back(super::Action::Model {
                id: pick.id,
                effort: pick.effort,
                save: pick.save,
                fast,
            });
            return;
        }
        let fast_now = self.current_model().as_ref() == Some(&Choice::Model(pick.id.clone()))
            && self.session.meta.fast;
        let fast_label = if fast_now {
            "Fast (active) · increased usage"
        } else {
            "Fast · increased usage"
        };
        let rows = [(false, "Default"), (true, fast_label)]
            .into_iter()
            .map(|(fast, label)| {
                Pick {
                    fast: Some(fast),
                    ..pick.clone()
                }
                .row(label)
            })
            .collect();
        self.stage(MenuKind::Speed, rows, None);
    }

    pub(in crate::app) fn start_models(&mut self, query: &str) {
        let active = self.current_model();
        self.status = None;
        self.open_menu(MenuKind::Model, Vec::new(), active);
        if let Some(menu) = &mut self.menu {
            menu.show_all_models = !query.is_empty();
            menu.paste(query);
        }
    }

    pub(in crate::app) fn current_model(&self) -> Option<Choice> {
        self.session
            .settings
            .as_ref()
            .filter(|s| !crate::app::host::is_unconfigured(&s.model))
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
            && !rows.iter().any(|r| r.id == id)
        {
            catalog.offline.retain(|r| r.id != id);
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
            let scoped =
                (!patterns.is_empty()).then(|| host.cycle_order(catalog.rows.clone(), patterns));
            Ok((catalog, scoped))
        });
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        self.scheduler.immediate();
        let restore = std::mem::take(&mut menu.restore_models);
        let (snapshot, scoped) = match rows {
            Ok(rows) => rows,
            Err(err) => {
                self.menu = None;
                self.status = Some(format!("Could not load models: {err}"));
                self.update_complete();
                return;
            }
        };
        menu.loading = !restore && refresh.is_none();
        menu.warning = refresh.and_then(Result::err);
        let browse_len = snapshot.rows.len();
        let default = host.default_model().map(Choice::Model);
        let (rows, facts) = catalog(snapshot, menu.active.as_ref(), default.as_ref());
        // Saved order controls cycling, not how the picker groups providers.
        let scoped = scoped.map(|mut rows| {
            sort_models(&mut rows, menu.active.as_ref(), default.as_ref(), &facts);
            Choice::rows(rows, Choice::Model)
        });
        menu.default_model = default;
        menu.models.facts = facts;
        if rows != menu.all_rows || scoped != menu.scoped_rows || menu.browse_len != browse_len {
            menu.browse_len = browse_len;
            menu.scoped_rows = scoped;
            let selected = menu
                .picker
                .selected()
                .filter(|row| row.available)
                .map(|row| row.id.clone());
            menu.all_rows = rows;
            // A scope edit or discovery refresh can remove the entire provider.
            // Validate against the list before search, not just its current matches.
            if let Some(provider) = &menu.models.filter
                && !menu.providers().any(|p| p == provider)
            {
                menu.models.filter = None;
            }
            if let Some(id) = selected {
                menu.filter(Some(id));
            } else {
                menu.query_changed();
            }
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
