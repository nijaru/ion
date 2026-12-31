use super::{Choice, Menu, MenuScreen};
use crate::{PickerRow, TuiApp, app::model_list::Models};

#[derive(Default)]
pub(in crate::app) struct ModelBrowser {
    pub models: Models,

    pub default_model: Option<Choice>,
    pub(super) filter: Option<String>,
    pub promoted: std::collections::HashSet<String>,
    pub browse_len: usize,
    // Only literal, saved lists are safe to edit directly. Keep the displayed snapshot for CAS.
    pub(super) favorites: Option<Vec<String>>,
    discovery: Discovery,
}

#[derive(Default)]
enum Discovery {
    #[default]
    Loading,
    Refreshing,
    Failed,
    Ready,
    Restore,
}

impl ModelBrowser {
    pub(super) fn offer_options(&self, id: &str, explicit: bool) -> bool {
        let Some(facts) = self.models.facts.get(id) else {
            return false;
        };
        let Some(meta) = facts.controls else {
            return false;
        };
        // An obsolete saved level can't supply a default for this route.
        (super::configurable_thinking(meta) || meta.default_fast.is_some())
            && (explicit || (!facts.quick_select && meta.effective_default().is_none()))
    }

    pub(super) fn loading(&self) -> bool {
        matches!(self.discovery, Discovery::Loading | Discovery::Refreshing)
    }

    pub(in crate::app) fn failed(&self) -> bool {
        matches!(self.discovery, Discovery::Failed)
    }

    pub(super) fn retry(&mut self) {
        self.discovery = Discovery::Loading;
    }

    // Rebuild from cache on return. Only restart an interrupted discovery.
    pub(super) fn restore(&mut self) {
        self.discovery = if self.loading() {
            Discovery::Loading
        } else {
            Discovery::Restore
        };
    }

    fn source<'a>(&self, rows: &'a [PickerRow<Choice>], query: &str) -> &'a [PickerRow<Choice>] {
        // An explicit provider search includes offline models even before typing.
        if self.filter.is_none() && query.trim().is_empty() {
            &rows[..self.browse_len]
        } else {
            rows
        }
    }

    pub(super) fn matching_rows(
        &mut self,
        rows: &[PickerRow<Choice>],
        query: &str,
    ) -> Vec<PickerRow<Choice>> {
        let source = self.source(rows, query);
        let mut matches = if query.trim().is_empty() {
            source.to_vec()
        } else {
            rank_in(source, rows, query)
        };
        if let Some(provider) = &self.filter {
            matches.retain(|row| provider_id(row) == Some(provider));
        }
        self.models.measure_rows(&matches);
        matches
    }

    fn has_filter_provider(&self, rows: &[PickerRow<Choice>]) -> bool {
        self.filter
            .as_deref()
            .is_some_and(|id| rows.iter().any(|r| provider_id(r) == Some(id)))
    }
}

fn provider_id(row: &PickerRow<Choice>) -> Option<&str> {
    match &row.id {
        Choice::Model(id) => id.split_once('/').map(|(p, _)| p),
        _ => None,
    }
}

impl MenuScreen {
    pub(in crate::app) fn model_list(&self) -> Option<&Models> {
        match self {
            Self::Models(b) => Some(&b.models),
            Self::Scoped(b) => Some(&b.models),
            _ => None,
        }
    }

    pub(in crate::app) fn default_model(&self) -> Option<&Choice> {
        match self {
            Self::Models(b) => b.default_model.as_ref(),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) struct Pick {
    pub(super) id: String,
    owner: crate::ExpectedOwner,
    effort: Option<ion_ai::Effort>,
    saved_fast: bool,
    fast: Option<bool>,
}

fn speed_rows(default: bool, choice: impl Fn(bool) -> Choice) -> Vec<PickerRow<Choice>> {
    [
        (false, "standard", "normal usage"),
        (true, "fast", "increased usage"),
    ]
    .into_iter()
    .map(|(fast, name, usage)| {
        let mark = if fast == default { "  default" } else { "" };
        PickerRow {
            id: choice(fast),
            label: format!("{name:<8}  {usage}{mark}"),
            available: true,
        }
    })
    .collect()
}

impl Pick {
    pub(in crate::app) fn enter_label(&self) -> &'static str {
        if self.fast.is_none() {
            "next"
        } else {
            "select"
        }
    }

    pub(in crate::app) fn detail(&self, screen: &MenuScreen, room: u16) -> String {
        use crate::display::{clip, width};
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
        if matches!(screen, MenuScreen::Thinking) {
            fit_with_suffix("")
        } else {
            let effort = self
                .effort
                .map_or("provider default", ion_ai::Effort::label);
            fit_with_suffix(&format!(" · {effort}"))
        }
    }

    pub(super) fn thinking_rows(&self, meta: crate::ModelMeta) -> Vec<PickerRow<Choice>> {
        super::thinking_choices(meta)
            .map(|effort| {
                let label = super::effort_label(effort, meta);
                Pick {
                    effort,
                    ..self.clone()
                }
                .row(label)
            })
            .collect()
    }

    fn row(self, label: impl Into<String>) -> PickerRow<Choice> {
        PickerRow {
            id: Choice::Pick(self),
            label: label.into(),
            available: true,
        }
    }
}

impl Menu {
    pub(in crate::app) fn staged(&self) -> Option<&Pick> {
        match &self.picker.selected()?.id {
            Choice::Pick(pick) => Some(pick),
            _ => None,
        }
    }

    pub(super) fn model_default(&self) -> Option<&str> {
        let mut menu = self;
        while menu.staged().is_some() {
            menu = menu.parent.as_deref()?;
        }
        match menu.screen.default_model()? {
            Choice::Model(id) => Some(id),
            _ => None,
        }
    }

    pub(super) fn filter_provider(&mut self, provider: Option<String>) {
        let MenuScreen::Models(browser) = &mut self.screen else {
            return;
        };
        // The explicit filter replaces a known namespace, not a vendor path
        // inside a model ID. Keep the original search text and effort suffix.
        if resolve(&self.all_rows, &self.query).provider.is_some()
            && let Some((_, model)) = self.query.split_once('/')
        {
            self.query = model.to_owned();
        } else if browser.filter == provider {
            return;
        }
        browser.filter = provider;
        self.query_changed();
    }

    pub(in crate::app) fn discovery_provider(&self) -> Option<String> {
        if let MenuScreen::Models(browser) = &self.screen
            && browser.filter.is_some()
        {
            return browser.filter.clone();
        }
        resolve(&self.all_rows, &self.query)
            .provider
            .map(str::to_owned)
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

    fn providers(&self) -> impl Iterator<Item = &str> {
        let source = match &self.screen {
            MenuScreen::Models(browser) => browser.source(&self.all_rows, &self.query),
            _ => &[],
        };
        source.iter().filter_map(provider_id)
    }
}

impl TuiApp {
    pub(super) fn choose_model_provider(&mut self) {
        let Some(menu) = self.session.menu.as_ref() else {
            return;
        };
        let MenuScreen::Models(browser) = &menu.screen else {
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
        self.push_menu(
            MenuScreen::ModelProvider,
            rows,
            Some(Choice::ModelProvider(browser.filter.clone())),
        );
    }

    pub(super) fn model_options(&mut self, id: String, effort: Option<ion_ai::Effort>) {
        let Some(menu) = self.session.menu.as_ref() else {
            return;
        };
        let MenuScreen::Models(browser) = &menu.screen else {
            return;
        };
        let Some(facts) = browser.models.facts.get(&id) else {
            return;
        };
        let Some(meta) = facts.controls else { return };
        let pick = Pick {
            owner: menu.selected_owner(),
            id: id.clone(),
            effort,
            saved_fast: meta.default_fast.unwrap_or(false),
            fast: meta.default_fast.is_none().then_some(false),
        };
        if meta.efforts.levels().next().is_some() {
            let rows = pick.thinking_rows(meta);
            // Default is the initial cursor for a new route, not an active setting.
            let active = (menu.active.as_ref() == Some(&Choice::Model(id))).then(|| {
                Choice::Pick(Pick {
                    effort: self
                        .session
                        .snapshot
                        .settings
                        .as_ref()
                        .and_then(|s| s.effort),
                    ..pick.clone()
                })
            });
            let preferred = if active.is_none() {
                effort.or(meta.effective_default())
            } else {
                effort
            };
            self.push_menu(MenuScreen::Thinking, rows, active);
            if preferred.is_some()
                && let Some(menu) = &mut self.session.menu
            {
                menu.filter(Some(Choice::Pick(Pick {
                    effort: preferred,
                    ..pick
                })));
            }
        } else if meta.default_fast.is_some() {
            self.finish_pick(pick);
        }
    }

    pub(super) fn finish_pick(&mut self, pick: Pick) {
        if let Some(fast) = pick.fast {
            self.session.menu = None;
            self.session.actions.push_back(super::Action::Model {
                id: pick.id,
                owner: pick.owner,
                options: crate::ModelOptions {
                    effort: crate::EffortChoice::Exact(pick.effort),
                    save: crate::ModelSave::Remember,
                    fast: Some(fast),
                },
            });
            return;
        }
        let current = self.current_model() == Some(Choice::Model(pick.id.clone()));
        let choice = |fast| {
            Choice::Pick(Pick {
                fast: Some(fast),
                ..pick.clone()
            })
        };
        let active = current.then(|| choice(self.session.snapshot.meta.fast));
        let rows = speed_rows(pick.saved_fast, choice);
        self.push_menu(MenuScreen::Speed, rows, active);
        if !current
            && pick.saved_fast
            && let Some(menu) = &mut self.session.menu
        {
            menu.filter(Some(choice(true)));
        }
    }

    pub(super) fn speed_menu(&mut self) {
        let meta = self.session.snapshot.meta;
        let Some(default) = meta.default_fast else {
            self.ui.status = Some("This model does not support speed tiers".into());
            return;
        };
        self.open_menu(
            MenuScreen::Speed,
            speed_rows(default, Choice::Speed),
            Some(Choice::Speed(meta.fast)),
        );
    }

    pub(in crate::app) fn speed_saved(&mut self, fast: bool) {
        self.session.snapshot.meta.default_fast = Some(fast);
        if let Some(menu) = &mut self.session.menu
            && matches!(menu.screen, MenuScreen::Speed)
        {
            menu.all_rows = speed_rows(fast, Choice::Speed);
            menu.picker.replace(menu.all_rows.clone());
        }
    }

    pub(in crate::app) fn browse_provider(&mut self, provider: String) {
        self.ui.status = None;
        let browser = ModelBrowser {
            filter: Some(provider),
            ..Default::default()
        };
        self.push_menu(
            MenuScreen::Models(browser),
            Vec::new(),
            self.current_model(),
        );
    }

    pub(in crate::app) fn start_models(&mut self, query: &str) {
        self.ui.status = None;
        self.open_menu(
            MenuScreen::Models(Default::default()),
            Vec::new(),
            self.current_model(),
        );
        if let Some(menu) = &mut self.session.menu {
            menu.paste(query);
        }
    }

    pub(in crate::app) fn current_model(&self) -> Option<Choice> {
        self.session
            .snapshot
            .settings
            .as_ref()
            .filter(|s| !ion_harness::routes::is_unconfigured(&s.model))
            .map(|s| Choice::Model(format!("{}/{}", s.model.provider.0, s.model.model.0)))
    }

    pub(in crate::app) fn models_request(&self) -> Option<u64> {
        self.session
            .menu
            .as_ref()
            .filter(|menu| match &menu.screen {
                MenuScreen::Models(browser) => {
                    browser.loading() || matches!(browser.discovery, Discovery::Restore)
                }
                MenuScreen::Scoped(browser) => browser.loading,
                _ => false,
            })
            .map(|menu| menu.token)
    }

    pub(in crate::app) fn refresh_models(&self) -> bool {
        self.session
            .menu
            .as_ref()
            .is_some_and(|menu| match &menu.screen {
                MenuScreen::Models(browser) => matches!(browser.discovery, Discovery::Refreshing),
                MenuScreen::Scoped(_) => true,
                _ => false,
            })
    }

    pub(in crate::app) async fn load_models(
        &mut self,
        token: u64,
        host: &impl crate::TuiHost,
        refresh: Option<Result<(), String>>,
    ) {
        self.model_rows(host, token, host.models().await, refresh);
    }

    pub(in crate::app) fn model_routes(
        &self,
        mut catalog: crate::ModelCatalog,
    ) -> crate::ModelCatalog {
        let rows = &mut catalog.rows;
        if let Some(Choice::Model(id)) = self.current_model()
            && !rows.iter().chain(&catalog.offline).any(|r| r.id == id)
        {
            // The peer's default is a usable selector even after live options
            // replace the cold catalog with concrete model names.
            let available = self.session.snapshot.peer().is_some_and(|peer| {
                catalog.agents.contains(peer)
                    && id
                        .split_once('/')
                        .is_some_and(|(_, m)| m == ion_agent::AGENT_DEFAULT_MODEL)
            });
            rows.push(PickerRow {
                label: id.clone(),
                id,
                available,
            });
        }
        catalog
    }

    pub(in crate::app) fn model_rows(
        &mut self,
        host: &impl crate::TuiHost,
        token: u64,
        rows: Result<crate::ModelCatalog, String>,
        refresh: Option<Result<(), String>>,
    ) {
        if self.models_request() != Some(token) {
            return;
        }
        if let Some(menu) = self
            .session
            .menu
            .as_mut()
            .filter(|m| matches!(m.screen, MenuScreen::Scoped(_)))
        {
            // Discovery must not replace the editor's saved baseline or draft.
            if let Some(result) = refresh {
                menu.refresh_scope(host, rows, result);
                self.session.scheduler.immediate();
            }
            return;
        }
        let rows = rows.map(|catalog| {
            let mut catalog = self.model_routes(catalog);
            let saved = std::mem::take(&mut catalog.saved);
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
            (catalog, scoped, editable.then_some(saved))
        });
        let Some(menu) = self.session.menu.as_mut() else {
            return;
        };
        self.session.scheduler.immediate();
        let MenuScreen::Models(browser) = &mut menu.screen else {
            return;
        };
        let (mut snapshot, mut scoped, favorites) = match rows {
            Ok(rows) => rows,
            Err(err) => {
                // The filter still owns input. A failed refresh also revokes
                // previously painted choices until the user retries.
                browser.discovery = Discovery::Failed;
                browser.browse_len = 0;
                menu.clear_rows();
                self.action_failed(format!("Could not load models: {err}"));
                return;
            }
        };
        browser.discovery = if refresh.is_some() || matches!(browser.discovery, Discovery::Restore)
        {
            Discovery::Ready
        } else {
            Discovery::Refreshing
        };
        // Native discovery can add models, but must not silently change
        // an already displayed provider between native and peer execution
        // or replace the peer command. Keep the old choices until reopened.
        let models = &browser.models;
        if models.facts.iter().any(|(id, old)| {
            old.connection.is_some()
                && snapshot
                    .facts
                    .get(id)
                    .is_some_and(|new| old.connection != new.connection)
        }) || (models.agents != snapshot.agents || models.agent_owners != snapshot.agent_owners)
            && menu.all_rows.iter().filter_map(provider_id).any(|p| {
                models.agents.contains(p) != snapshot.agents.contains(p)
                    || models.agent_owners.get(p) != snapshot.agent_owners.get(p)
            })
        {
            menu.warning = Some("Model ownership changed on disk; reopen /model".into());
            return;
        }
        // Cycle order can include placeholders for unresolved patterns. Only
        // promote real catalog rows into the favorites prefix.
        let catalog_ids: std::collections::HashSet<_> =
            snapshot.rows.iter().map(|r| &r.id).collect();
        let mut seen = std::collections::HashSet::new();
        scoped.retain(|r| catalog_ids.contains(&r.id) && seen.insert(r.id.clone()));
        snapshot.rows.retain(|r| seen.insert(r.id.clone()));
        snapshot.offline.retain(|r| seen.insert(r.id.clone()));
        browser.promoted = scoped.iter().map(|row| row.id.clone()).collect();
        let browse_len = scoped.len() + snapshot.rows.len();
        let default = snapshot.default_model.take().map(Choice::Model);
        browser.models.agents = std::mem::take(&mut snapshot.agents);
        browser.models.agent_owners = std::mem::take(&mut snapshot.agent_owners);
        let (rest, facts) = catalog(snapshot, menu.active.as_ref(), default.as_ref());
        let mut rows = Choice::rows(scoped, Choice::Model);
        rows.extend(rest);
        browser
            .models
            .prioritize(&mut rows[..browse_len], self.session.snapshot.peer());
        browser.favorites = favorites;
        browser.default_model = default;
        browser.models.facts = facts;
        if rows != menu.all_rows || browser.browse_len != browse_len {
            let selected = menu
                .picker
                .selected()
                // Don't let an automatic offline match mask a newly discovered
                // ready model. Always preserve deliberate navigation.
                .filter(|r| menu.navigated || (r.available && !menu.query.trim().is_empty()))
                .map(|row| row.id.clone());
            // Only a catalog refresh can remove a provider. Don't silently
            // fall back to unrelated models while the first results load.
            let known = browser.has_filter_provider(&menu.all_rows);
            browser.browse_len = browse_len;
            menu.all_rows = rows;
            if known && !browser.has_filter_provider(&menu.all_rows) {
                browser.filter = None;
            }
            if let Some(id) = selected {
                menu.filter(Some(id));
            } else {
                menu.query_changed();
            }
        } else {
            // Discovery can fill in context windows without changing any IDs.
            browser.models.measure_rows(menu.picker.rows());
        }
        // Native discovery never probes peers. Its failures must not hide the
        // selected peer's identity or launch policy.
        // A background refresh must not erase a foreground action failure.
        if menu.warning.is_none() && !menu.selected_peer() {
            menu.warning = refresh.and_then(Result::err);
        }
    }
}

impl Menu {
    pub(in crate::app) fn selected_peer(&self) -> bool {
        matches!((&self.screen, self.picker.selected().map(|r| &r.id)),
            (MenuScreen::Models(browser), Some(Choice::Model(id))) if browser.models.peer(id).is_some())
    }

    pub(in crate::app) fn selected_owner(&self) -> crate::ExpectedOwner {
        match (&self.screen, self.picker.selected().map(|r| &r.id)) {
            (MenuScreen::Models(browser), Some(Choice::Model(id))) => {
                crate::ExpectedOwner::catalog(
                    id,
                    &browser.models.agents,
                    &browser.models.agent_owners,
                    &browser.models.facts,
                )
            }
            _ => crate::ExpectedOwner::Native,
        }
    }
}

pub(in crate::app) fn catalog(
    crate::ModelCatalog {
        mut rows,
        offline,
        facts,
        ..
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
