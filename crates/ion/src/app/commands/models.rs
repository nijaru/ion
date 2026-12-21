use super::{Choice, MenuKind};
use crate::{PickerRow, TuiApp};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) struct Pick {
    id: String,
    pub(in crate::app) effort: Option<ion_ai::Effort>,
    default_effort: Option<ion_ai::Effort>,
    pub(super) save: bool,
    fast: Option<bool>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) struct StagedDetail {
    id: String,
    effort: Option<ion_ai::Effort>,
    default_effort: Option<ion_ai::Effort>,
    save: bool,
    speed_stage: bool,
}

impl StagedDetail {
    pub(in crate::app) fn lines(&self, room: u16, max_lines: usize) -> Vec<String> {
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
        if !self.speed_stage {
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
        let save_clause = match (self.save, self.effort) {
            (true, Some(_)) => "save model + effort",
            (true, None) => "save model",
            (false, _) => "",
        };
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
                match self.effort {
                    Some(_) => "save model+effort · speed not saved".into(),
                    None => "save model · speed not saved".into(),
                }
            }
        };
        if max_lines > 1 {
            return vec![identity, clip(&policy, room)];
        }
        // Single-line constrained height: keep persistence & speed notice ahead of model length.
        let suffix = format!(" · {policy}");
        vec![fit_with_suffix(&suffix)]
    }
}

impl Pick {
    fn row(self, label: impl Into<String>) -> PickerRow<Choice> {
        PickerRow {
            id: Choice::Pick(self),
            label: label.into(),
            available: true,
        }
    }
}

impl super::Menu {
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
    fn stage(
        &mut self,
        kind: MenuKind,
        rows: Vec<PickerRow<Choice>>,
        active: Option<Choice>,
        detail: StagedDetail,
    ) {
        let parent = self.menu.take().map(|mut menu| {
            // Returning from a staged picker stays on Surface::Picker; invalidate
            // the parked parent now so Esc never restores a stale acknowledgement.
            menu.picker.invalidate_paint();
            Box::new(menu)
        });
        self.open_menu(kind, rows, active);
        if let Some(menu) = &mut self.menu {
            menu.parent = parent;
            menu.staged = Some(detail);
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
            let current = (menu.active.as_ref() == Some(&Choice::Model(id.clone())))
                .then(|| self.session.settings.as_ref().and_then(|s| s.effort))
                .flatten();
            let active = Choice::Pick(Pick {
                effort: current,
                ..pick.clone()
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
            self.stage(
                MenuKind::Thinking,
                rows,
                Some(active),
                StagedDetail {
                    id,
                    effort: None,
                    default_effort,
                    save,
                    speed_stage: false,
                },
            );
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
        self.stage(
            MenuKind::Speed,
            rows,
            None,
            StagedDetail {
                id: pick.id,
                effort: pick.effort,
                default_effort: pick.default_effort,
                save: pick.save,
                speed_stage: true,
            },
        );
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
            let scoped = (!patterns.is_empty()).then(|| {
                Choice::rows(
                    host.cycle_order(catalog.rows.clone(), patterns),
                    Choice::Model,
                )
            });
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
    fn model(choice: Option<&Choice>) -> Option<&String> {
        match choice {
            Some(Choice::Model(id)) => Some(id),
            _ => None,
        }
    }
    let active = model(active);
    let default = model(default);
    let key = |row: &PickerRow<String>| {
        (
            !row.available,
            active != Some(&row.id),
            default != Some(&row.id),
        )
    };
    // Offline entries participate in search, but not in unfiltered browsing.
    let (ready, offline) = rows.split_at_mut(browse);
    for group in [ready, offline] {
        group.sort_by(|a, b| {
            key(a)
                .cmp(&key(b))
                .then_with(|| crate::models::compare(&a.id, &b.id, &facts))
        });
    }
    (Choice::rows(rows, Choice::Model), facts)
}

pub(in crate::app) fn resolve<'a>(
    rows: &[PickerRow<Choice>],
    query: &'a str,
) -> crate::ModelQuery<'a> {
    let ids = rows.iter().map(|r| match &r.id {
        Choice::Model(id) => id.as_str(),
        _ => "",
    });
    crate::ModelQuery::resolve(query.trim(), ids)
}

#[cfg(test)]
fn rank(rows: &[PickerRow<Choice>], query: &str) -> Vec<PickerRow<Choice>> {
    rank_in(rows, rows, query)
}

pub(in crate::app) fn rank_in(
    rows: &[PickerRow<Choice>],
    all: &[PickerRow<Choice>],
    query: &str,
) -> Vec<PickerRow<Choice>> {
    let resolved = resolve(all, query);
    let literal = resolved.name;
    let folded = literal.to_lowercase();
    let query = folded.as_str();
    let qualified = resolved.provider;
    // Once the provider is fixed, it cannot also satisfy the model query.
    let search = if qualified.is_some() {
        query.split_once('/').map_or(query, |(_, model)| model)
    } else {
        query
    };
    let terms: Vec<_> = search
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|s| !s.is_empty())
        .collect();
    if terms.is_empty() && qualified.is_none() {
        return rows.to_vec();
    }
    let mut ranked: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let Choice::Model(id) = &row.id else {
                return None;
            };
            let exact_route = id == literal;
            let id = id.to_lowercase();
            // Unresolved scope patterns may have no provider segment.
            let (provider, model) = id.split_once('/').unwrap_or(("", &id));
            if qualified.is_some_and(|p| !provider.eq_ignore_ascii_case(p)) {
                return None;
            }
            let leaf = model.rsplit('/').next().unwrap_or(model);
            let priority = if id == query || provider == query {
                0
            } else if model == search || leaf == search {
                1
            } else if terms.contains(&provider) {
                2
            } else {
                3
            };
            let mut total = (0, 0, 0);
            for term in &terms {
                if qualified.is_none() && term == &provider {
                    continue;
                }
                let (kind, distance, pos) = qualified
                    .is_none()
                    .then_some(id.as_str())
                    .into_iter()
                    .chain([model, leaf])
                    .filter_map(|field| score(field, term))
                    .min()?;
                total.0 += kind;
                total.1 += distance;
                total.2 += pos;
            }
            Some((
                (
                    !exact_route,
                    priority,
                    total.0,
                    !row.available,
                    total.1,
                    total.2,
                ),
                row,
            ))
        })
        .collect();
    ranked.sort_by_key(|(score, _)| *score);
    ranked.into_iter().map(|(_, row)| row.clone()).collect()
}

fn score(text: &str, query: &str) -> Option<(usize, usize, usize)> {
    if text == query {
        return Some((0, 0, 0));
    }
    if let Some(i) = text.find(query) {
        // A longer version or variant isn't a worse prefix match.
        if i == 0 {
            let numbered = text.as_bytes()[query.len()].is_ascii_digit();
            return Some((1, 0, usize::from(!numbered)));
        }
        return Some((2, i, text.len()));
    }
    let mut chars = text.char_indices();
    let mut query = query.chars();
    let first = query.next()?;
    let (start, _) = chars.find(|&(_, c)| c == first)?;
    let mut end = start;
    for c in query {
        end = chars.find(|&(_, ch)| ch == c)?.0;
    }
    Some((3, end - start, start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Key;

    fn row(id: &str) -> PickerRow<String> {
        PickerRow {
            id: id.into(),
            label: id.into(),
            available: true,
        }
    }

    #[test]
    fn fuzzy_query_ranks_exact_prefix_substring_then_subsequence() {
        let rows = Choice::rows(
            [
                "local/q-w-e-n",
                "local/fast-qwen",
                "local/qwen4",
                "local/Qwen",
                "local/llama",
            ]
            .map(row)
            .to_vec(),
            Choice::Model,
        );
        let ranked = rank(&rows, "qwen");
        assert_eq!(
            ranked.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            [
                "local/Qwen",
                "local/qwen4",
                "local/fast-qwen",
                "local/q-w-e-n"
            ]
        );
        assert_eq!(rank(&rows, "l/qw").len(), 4);
    }

    #[test]
    fn qualified_search_ranks_the_provider_before_a_proxy_with_the_same_id() {
        let rows = Choice::rows(
            [
                "proxy/openai/gpt-6.3-astra",
                "openai/gpt-6.3-astra",
                "local/astra",
            ]
            .map(row)
            .to_vec(),
            Choice::Model,
        );
        for query in [
            "openai/gpt-6.3-astra",
            "openai/gpt",
            "astra openai",
            " openai  astra ",
        ] {
            let ranked = rank(&rows, query);
            assert_eq!(
                ranked.len(),
                if query.contains('/') { 1 } else { 2 },
                "{query}"
            );
            assert_eq!(ranked[0].label, "openai/gpt-6.3-astra", "{query}");
        }
        assert_eq!(rank(&rows, "astra")[0].label, "local/astra");
    }

    #[test]
    fn qualified_search_matches_the_suffix_only_against_the_model() {
        let rows = Choice::rows(
            ["local/alpha", "local/vendor/local-mini", "proxy/local"]
                .map(row)
                .to_vec(),
            Choice::Model,
        );
        for query in ["local/local", "LOCAL/loc", "local/local:high"] {
            let ranked = rank(&rows, query);
            assert_eq!(ranked.len(), 1, "{query}");
            assert_eq!(ranked[0].label, "local/vendor/local-mini");
        }
        assert_eq!(rank(&rows, "local/").len(), 2);
        assert!(rank(&rows, "local/localalpha").is_empty());
    }

    #[test]
    fn case_distinct_routes_can_be_selected_by_their_full_id() {
        let rows = Choice::rows(["local/a", "local/A"].map(row).to_vec(), Choice::Model);
        for query in ["local/A", "local/a"] {
            assert_eq!(rank(&rows, query)[0].label, query);
        }
    }

    #[test]
    fn staged_selection_keeps_the_draft_and_commits_only_on_final_confirmation() {
        let mut app = TuiApp::new(80, 24);
        app.composer.insert("draft");
        app.start_models("");
        let token = app.models_request().unwrap();
        let mut catalog = crate::ModelCatalog::from(vec![row("a/local"), row("b/model")]);
        catalog.facts.insert(
            "b/model".into(),
            crate::ModelFacts {
                controls: Some(crate::ModelMeta {
                    efforts: Some(&[ion_ai::Effort::High]),
                    ..Default::default()
                }),
                priority: true,
                ..Default::default()
            },
        );
        app.model_rows(&(), token, Ok(catalog), Some(Ok(())));
        let mut out = crate::ShadowDiff::new(Vec::new());
        for key in [
            Key::ShiftTab,
            Key::Enter,
            Key::End,
            Key::Enter,
            Key::Escape,
            Key::Enter,
            Key::Down,
        ] {
            app.render(std::time::Instant::now(), &mut out).unwrap();
            app.step(crate::TermEvent::Key(key), None).unwrap();
            assert_eq!(app.next_action(), None, "{key:?}");
        }
        app.render(std::time::Instant::now(), &mut out).unwrap();
        app.key(Key::Ctrl('s'));
        assert_eq!(
            app.next_action(),
            Some(crate::Action::Model {
                id: "b/model".into(),
                effort: Some(ion_ai::Effort::High),
                save: true,
                fast: true
            })
        );
        assert_eq!(app.composer.text(), "draft");
    }

    #[test]
    fn confirmation_preserves_effort_but_refresh_can_reveal_a_literal_id() {
        for literal in [false, true] {
            let mut app = TuiApp::new(80, 24);
            app.start_models("same:low");
            let token = app.models_request().unwrap();
            let mut rows = vec![row("local/same"), row("peer/same")];
            app.model_rows(&(), token, Ok(rows.clone().into()), None);
            if literal {
                rows.push(row("local/same:low"));
            }
            app.model_rows(&(), token, Ok(rows.into()), Some(Ok(())));
            app.render(
                std::time::Instant::now(),
                &mut crate::ShadowDiff::new(Vec::new()),
            )
            .unwrap();
            app.key(Key::Enter);
            assert_eq!(
                app.next_action(),
                Some(crate::Action::Model {
                    id: if literal {
                        "local/same:low"
                    } else {
                        "local/same"
                    }
                    .into(),
                    fast: false,
                    effort: (!literal).then_some(ion_ai::Effort::Low),
                    save: false,
                })
            );
        }
    }

    #[test]
    fn initial_query_prefers_the_best_match_over_the_active_model() {
        let mut app = TuiApp::new(80, 24);
        app.start_models("qwen");
        app.menu.as_mut().unwrap().active = Some(Choice::Model("local/qwen-long".into()));
        let token = app.models_request().unwrap();
        app.model_rows(
            &(),
            token,
            Ok(["local/qwen-long", "local/qwen4"].map(row).to_vec().into()),
            Some(Ok(())),
        );
        assert_eq!(
            app.menu.unwrap().picker.selected().unwrap().label,
            "local/qwen4"
        );
    }

    struct ScopedHost;

    impl crate::TuiHost for ScopedHost {
        fn models(&self) -> Result<crate::ModelCatalog, String> {
            Ok([
                ("local/a", true),
                ("local/b", true),
                ("local/c", true),
                ("local/off", false),
            ]
            .map(|(id, available)| PickerRow {
                id: id.into(),
                label: id.into(),
                available,
            })
            .to_vec()
            .into())
        }

        fn saved_models(&self) -> Result<Vec<String>, String> {
            Ok(vec!["local/c".into(), "local/a".into()])
        }

        fn default_model(&self) -> Option<String> {
            Some("local/b".into())
        }
    }

    #[test]
    fn model_picker_defaults_to_the_configured_scope_and_tab_switches_to_all() {
        let mut app = TuiApp::new(80, 24);
        app.composer.insert("draft");
        app.start_models("");
        app.menu.as_mut().unwrap().active = Some(Choice::Model("local/a".into()));
        let token = app.models_request().unwrap();
        app.load_models(token, &ScopedHost, Some(Ok(())));
        let menu = app.menu.as_ref().unwrap();
        assert_eq!(menu.title(), "Model (2/2) · Selected");
        assert_eq!(
            menu.picker
                .visible()
                .iter()
                .map(|row| row.id.clone())
                .collect::<Vec<_>>(),
            [
                Choice::Model("local/c".into()),
                Choice::Model("local/a".into())
            ]
        );
        app.key(Key::Tab);
        let menu = app.menu.as_ref().unwrap();
        assert_eq!(menu.title(), "Model (1/4) · All");
        assert_eq!(
            menu.picker
                .visible()
                .iter()
                .map(|row| row.id.clone())
                .collect::<Vec<_>>(),
            [
                Choice::Model("local/a".into()),
                Choice::Model("local/b".into()),
                Choice::Model("local/c".into()),
                Choice::Model("local/off".into()),
            ]
        );
        assert_eq!(app.composer.text(), "draft");
        app.menu.as_mut().unwrap().paste("c");
        app.key(Key::Tab);
        assert!(app.menu.as_ref().unwrap().title().ends_with(" · Selected"));
        assert_eq!(app.menu.as_ref().unwrap().query, "c");
        assert_eq!(app.composer.text(), "draft");
    }

    #[test]
    fn scoped_picker_never_selects_an_unavailable_or_offline_route() {
        struct Offline;
        impl crate::TuiHost for Offline {
            fn models(&self) -> Result<crate::ModelCatalog, String> {
                Ok(vec![PickerRow {
                    id: "local/off".into(),
                    label: "local/off".into(),
                    available: false,
                }]
                .into())
            }

            fn saved_models(&self) -> Result<Vec<String>, String> {
                Ok(vec!["local/off".into()])
            }
        }
        let mut app = TuiApp::new(80, 24);
        app.start_models("");
        let token = app.models_request().unwrap();
        app.load_models(token, &Offline, Some(Ok(())));
        app.key(Key::Enter);
        assert_eq!(app.next_action(), None);
        assert!(app.menu.is_some());
    }

    #[test]
    fn refresh_drops_only_a_vanished_provider_filter() {
        let mut app = TuiApp::new(80, 24);
        app.start_models("beta");
        let token = app.models_request().unwrap();
        let load = |app: &mut TuiApp, ids: &[&str], refresh| {
            let rows = ids.iter().copied().map(row).collect::<Vec<_>>();
            app.model_rows(&(), token, Ok(rows.into()), refresh);
        };
        load(&mut app, &["lab/alpha", "peer/beta"], None);
        app.key(Key::Ctrl('p'));
        load(&mut app, &["lab/other", "peer/beta"], None);
        let menu = app.menu.as_ref().unwrap();
        assert_eq!(menu.models.filter.as_deref(), Some("lab"));
        assert_eq!(menu.picker.len(), 0);
        load(&mut app, &["peer/beta", "peer/other"], Some(Ok(())));
        let menu = app.menu.as_ref().unwrap();
        assert_eq!(menu.models.filter, None);
        assert_eq!(menu.query, "beta");
        assert_eq!(menu.picker.selected().unwrap().label, "peer/beta");
    }

    #[test]
    fn refresh_keeps_the_highlight_but_typing_selects_the_best_match() {
        let mut app = TuiApp::new(80, 24);
        app.start_models("qw");
        let token = app.models_request().unwrap();
        app.model_rows(
            &(),
            token,
            Ok(["local/qwen-a", "local/qwen-b"].map(row).to_vec().into()),
            None,
        );
        app.key(Key::Down);
        app.model_rows(
            &(),
            token,
            Ok(["local/qwen-b", "local/qw"].map(row).to_vec().into()),
            Some(Ok(())),
        );
        let select = |app: &TuiApp| {
            app.menu
                .as_ref()
                .unwrap()
                .picker
                .selected()
                .unwrap()
                .label
                .clone()
        };
        assert_eq!(select(&app), "local/qwen-b");
        assert_eq!(app.menu.as_ref().unwrap().picker.len(), 2);
        app.key(Key::Char('e'));
        assert_eq!(select(&app), "local/qwen-b");
        app.key(Key::Escape);
        app.start_models("");
        app.model_rows(
            &(),
            token,
            Ok(vec![row("late")].into()),
            Some(Err("late warning".into())),
        );
        assert!(app.menu.as_ref().unwrap().warning.is_none());
        assert_eq!(app.menu.as_ref().unwrap().picker.len(), 0);
    }

    #[test]
    fn returning_from_staged_picker_requires_repaint_before_confirming() {
        let mut app = TuiApp::new(80, 24);
        app.start_models("");
        let token = app.models_request().unwrap();
        let mut catalog = crate::ModelCatalog::from(vec![row("b/model")]);
        catalog.facts.insert(
            "b/model".into(),
            crate::ModelFacts {
                controls: Some(crate::ModelMeta {
                    efforts: Some(&[ion_ai::Effort::High]),
                    ..Default::default()
                }),
                priority: true,
                ..Default::default()
            },
        );
        app.model_rows(&(), token, Ok(catalog), Some(Ok(())));
        let mut out = crate::ShadowDiff::new(Vec::new());
        app.render(std::time::Instant::now(), &mut out).unwrap();
        app.step(crate::TermEvent::Key(Key::Enter), None).unwrap();
        assert_eq!(app.menu.as_ref().unwrap().kind, MenuKind::Thinking);
        app.render(std::time::Instant::now(), &mut out).unwrap();

        // Returning to Model stays on Surface::Picker; it must still wait for a fresh paint.
        app.step(crate::TermEvent::Key(Key::Escape), None).unwrap();
        assert_eq!(app.menu.as_ref().unwrap().kind, MenuKind::Model);
        app.step(crate::TermEvent::Key(Key::Enter), None).unwrap();
        assert_eq!(app.menu.as_ref().unwrap().kind, MenuKind::Model);
        app.step(crate::TermEvent::Key(Key::Ctrl('s')), None)
            .unwrap();
        assert_eq!(app.menu.as_ref().unwrap().kind, MenuKind::Model);

        // Once painted and acknowledged, confirmation advances normally.
        app.render(std::time::Instant::now(), &mut out).unwrap();
        app.step(crate::TermEvent::Key(Key::Enter), None).unwrap();
        assert_eq!(app.menu.as_ref().unwrap().kind, MenuKind::Thinking);
    }

    #[test]
    fn single_provider_cycling_keeps_selection_and_offline_filter_clears_on_empty_query() {
        let mut app = TuiApp::new(80, 24);
        app.start_models("");
        let token = app.models_request().unwrap();
        let mut catalog = crate::ModelCatalog::from(vec![row("local/a"), row("local/b")]);
        catalog.offline.push(PickerRow {
            id: "offline/m1".into(),
            label: "offline/m1".into(),
            available: false,
        });
        app.model_rows(&(), token, Ok(catalog), Some(Ok(())));
        app.key(Key::Down);
        assert_eq!(
            app.menu.as_ref().unwrap().picker.selected().unwrap().label,
            "local/b"
        );
        for key in [Key::Ctrl('p'), Key::Tab, Key::ShiftTab] {
            app.key(key);
            assert_eq!(
                app.menu.as_ref().unwrap().picker.selected().unwrap().label,
                "local/b",
                "{key:?}"
            );
        }

        // Searching brings offline providers into the search/cycle domain.
        app.menu.as_mut().unwrap().paste("m1");
        app.key(Key::Ctrl('p'));
        assert_eq!(
            app.menu.as_ref().unwrap().models.filter.as_deref(),
            Some("local")
        );
        app.key(Key::Ctrl('p'));
        assert_eq!(
            app.menu.as_ref().unwrap().models.filter.as_deref(),
            Some("offline")
        );
        // Clearing the query returns to the ready-only browse domain and clears the offline filter.
        app.key(Key::Ctrl('u'));
        assert_eq!(app.menu.as_ref().unwrap().models.filter, None);
    }

    #[test]
    fn staged_thinking_and_speed_show_route_default_effort_and_accurate_save_state() {
        let mut app = TuiApp::new(40, 17);
        app.session.settings = Some(ion_agent::SessionSettings {
            model: ion_ai::ModelRef {
                provider: ion_ai::ProviderId("openai-codex".into()),
                model: ion_ai::ModelId("gpt-6.3-astra".into()),
            },
            effort: Some(ion_ai::Effort::High),
            cwd: "/project".into(),
            context_window: None,
            context_tokens: None,
            auto_compact: true,
            model_available: true,
            compaction_model: None,
            compaction_available: true,
        });
        app.session.meta.fast = true;
        app.start_models("");
        let token = app.models_request().unwrap();
        let mut catalog = crate::ModelCatalog::from(vec![row("openai-codex/gpt-6.3-astra")]);
        catalog.facts.insert(
            "openai-codex/gpt-6.3-astra".into(),
            crate::ModelFacts {
                controls: Some(crate::ModelMeta {
                    default_effort: Some(ion_ai::Effort::High),
                    efforts: Some(&[ion_ai::Effort::Low, ion_ai::Effort::High]),
                    ..Default::default()
                }),
                priority: true,
                ..Default::default()
            },
        );
        app.model_rows(&(), token, Ok(catalog), Some(Ok(())));
        let mut out = crate::ShadowDiff::new(Vec::new());
        app.render(std::time::Instant::now(), &mut out).unwrap();

        // Ctrl+S into Thinking shows the known route default on the Default row.
        app.step(crate::TermEvent::Key(Key::Ctrl('s')), None)
            .unwrap();
        let thinking = app.menu.as_ref().unwrap();
        assert_eq!(thinking.kind, MenuKind::Thinking);
        assert_eq!(thinking.picker.rows()[0].label, "Default (high)");

        // Selecting Default (no explicit effort) into Speed says "save model", not "+ effort".
        app.step(crate::TermEvent::Key(Key::Home), None).unwrap();
        app.render(std::time::Instant::now(), &mut out).unwrap();
        app.step(crate::TermEvent::Key(Key::Enter), None).unwrap();
        let speed = app.menu.as_ref().unwrap();
        assert_eq!(speed.kind, MenuKind::Speed);
        assert_eq!(speed.picker.selected().unwrap().label, "Default");
        assert_eq!(
            speed.picker.rows()[1].label,
            "Fast (active) · increased usage"
        );
        let detail = speed.staged.as_ref().unwrap().lines(36, 2).join(" | ");
        assert!(detail.contains("default (high)"), "{detail}");
        assert!(detail.contains("save model"), "{detail}");
        assert!(!detail.contains("effort"), "{detail}");
        assert!(detail.contains("speed not saved"), "{detail}");

        // Back to Thinking and choosing explicit Low says "save model+effort" / "save model + effort".
        app.step(crate::TermEvent::Key(Key::Escape), None).unwrap();
        app.render(std::time::Instant::now(), &mut out).unwrap();
        app.step(crate::TermEvent::Key(Key::Down), None).unwrap();
        app.step(crate::TermEvent::Key(Key::Down), None).unwrap();
        app.render(std::time::Instant::now(), &mut out).unwrap();
        app.step(crate::TermEvent::Key(Key::Enter), None).unwrap();
        let detail = app
            .menu
            .as_ref()
            .unwrap()
            .staged
            .as_ref()
            .unwrap()
            .lines(36, 2)
            .join(" | ");
        assert!(detail.contains("low"), "{detail}");
        assert!(
            detail.contains("save model+effort") || detail.contains("save model + effort"),
            "{detail}"
        );
        assert!(detail.contains("speed not saved"), "{detail}");
    }
}
