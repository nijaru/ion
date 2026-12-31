use crate::app::keys::{CLEAR, backspace};
use unicode_segmentation::UnicodeSegmentation;

use super::{Choice, Key, Menu, MenuScreen, PickerRow, TuiApp, models};
use MenuScreen::*;

impl TuiApp {
    /// A failed picker action belongs to that picker. Do not replace a
    /// conversation warning underneath it (or hide the failure until close).
    pub(in crate::app) fn action_failed(&mut self, message: String) {
        if let Some(menu) = &mut self.session.menu {
            menu.warning = Some(message);
        } else {
            self.session.warning = Some(message);
        }
        self.session.scheduler.immediate();
    }

    /// Open a root menu, replacing the entire navigation stack.
    pub(in crate::app) fn open_menu(
        &mut self,
        screen: MenuScreen,
        rows: Vec<PickerRow<Choice>>,
        active: Option<Choice>,
    ) {
        self.session.menu = None;
        self.push_menu(screen, rows, active);
    }

    pub(in crate::app) fn model_pin_saved(&mut self, id: &str, pin: bool) {
        while self
            .session
            .menu
            .as_ref()
            .is_some_and(|m| m.staged().is_some())
        {
            self.return_menu();
        }
        if let Some(menu) = &mut self.session.menu
            && let Models(browser) = &mut menu.screen
        {
            browser.default_model = pin.then(|| Choice::Model(id.into()));
            menu.picker.invalidate_paint();
        }
    }

    pub(super) fn return_menu(&mut self) -> Option<&mut Menu> {
        self.session.menu = self.session.menu.take()?.parent.map(|parent| *parent);
        let menu = self.session.menu.as_mut()?;
        if let Models(browser) = &mut menu.screen {
            browser.restore();
        }
        Some(menu)
    }

    pub(super) fn push_menu(
        &mut self,
        mut screen: MenuScreen,
        rows: Vec<PickerRow<Choice>>,
        active: Option<Choice>,
    ) {
        self.disarm();
        self.session.menu_token += 1;
        let mut picker = crate::Picker::default();
        if matches!(screen, Fork) {
            picker.reset_last(rows.clone());
        } else {
            picker.reset(rows.clone(), active.as_ref());
        }
        if let Models(browser) = &mut screen {
            browser.browse_len = rows.len();
            browser.models.measure_rows(&rows);
        }
        let parent = self.session.menu.take().map(|mut menu| {
            // Returning stays on the picker surface. Never restore its old acknowledgement.
            menu.picker.invalidate_paint();
            Box::new(menu)
        });
        self.session.menu = Some(Menu {
            screen,
            parent,
            picker,
            navigated: false,
            query: String::new(),
            all_rows: rows,
            active,
            warning: None,
            token: self.session.menu_token,
        });
        self.session.scheduler.immediate();
    }
}

impl MenuScreen {
    fn loading(&self) -> bool {
        match self {
            Models(browser) => browser.loading(),
            Scoped(browser) => browser.loading,
            Sessions(browser) => browser.loading(),
            Tree { loading } => *loading,
            _ => false,
        }
    }

    pub(in crate::app) fn detail(&self, room: u16) -> Option<&str> {
        match self {
            Manage(detail) => Some(detail),
            SearchProviders(_) => Some("Each fallback may receive the query and incur charges."),
            Agents => Some("Ion uses built-in tools · ACP peers run their own tools"),
            ManageAgent(_) => Some("External ACP agent · peer tools"),
            Handoff(h) => Some(h.detail(room)),
            Job { detail, .. } => detail.as_deref(),
            ControlInput => Some("Recorded locally · not for secrets"),
            _ => None,
        }
    }
}

impl Menu {
    /// Unwind to an existing destination without disturbing unrelated stacks.
    pub(super) fn return_to_providers(&mut self) -> bool {
        let mut link = &mut self.parent;
        while !matches!(link.as_deref().map(|m| &m.screen), Some(Providers)) {
            let Some(parent) = link else { return false };
            link = &mut parent.parent;
        }
        let Some(providers) = link.take() else {
            return false;
        };
        *self = *providers;
        true
    }

    pub(super) fn refresh_effort(&mut self, meta: crate::ModelMeta) {
        if !matches!(self.screen, Thinking) {
            return;
        }
        // A staged picker for another route has no active choice. Its
        // capabilities come from the catalog, not the connected peer.
        self.all_rows = match &mut self.active {
            Some(Choice::Thinking(_)) => super::thinking_rows(meta),
            Some(Choice::Pick(pick)) => pick.thinking_rows(meta),
            _ => return,
        };
        self.picker.replace(self.all_rows.clone());
    }

    pub(super) fn clear_rows(&mut self) {
        self.all_rows.clear();
        self.filter(None);
    }

    pub fn filterable(&self) -> bool {
        !matches!(
            self.screen,
            Thinking
                | Speed
                | Manage(_)
                | ManageAgent(_)
                | Handoff(_)
                | Discard
                | Review(_)
                | Job { .. }
        )
    }

    pub(in crate::app) fn filtered(&self) -> bool {
        !self.query.is_empty()
            && self.filterable()
            && !matches!(self.screen, Question(_) | ControlInput)
    }

    pub fn placeholder(&self) -> &'static str {
        match self.screen {
            Models(_) | Scoped(_) => "Search models…",
            Settings => "Type to filter · tools display status context",
            Fork | Prompts => "Search prompts…",
            Templates => "Search templates…",
            Tree { .. } => "Search branches and prompts…",
            Question(_) => "Reply · recorded and sent to the model",
            ControlInput => "Type one line…",
            Sessions(_) => "Search sessions…",
            Help => "Search actions, keys or commands…",
            _ => "Type to filter…",
        }
    }

    pub fn heading(&self, width: u16) -> String {
        let title = self.title();
        match &self.screen {
            Scoped(browser) => browser.draft.heading(title, width, browser.loading),
            _ => title,
        }
    }

    // Control menus keep the source row frozen while the live roster changes.
    pub(super) fn target_label(&self) -> Option<&str> {
        Some(&self.parent.as_ref()?.picker.selected()?.label)
    }

    pub fn title(&self) -> String {
        let title = match &self.screen {
            Agents => "Agent",
            ManageAgent(id) => return format!("ACP · {id}"),
            Handoff(h) => return h.title(),
            Models(_) => "Model",
            ModelProvider => "Filter by provider",
            Scoped(_) => "Selected models",
            Thinking => "Thinking",
            Speed => "Speed",
            Settings => "Settings",
            SearchProviders(_) => "Search providers",
            Providers => "Providers",
            Manage(_) => return self.provider_id().unwrap_or_default(),
            Login => "Sign in to a provider",
            Help => "Shortcuts and commands",
            SessionInfo => "Session information",
            Logout => "Remove stored credentials",
            Sessions(browser) => browser.title(),
            Fork => "Fork session",
            Tree { .. } => "Session tree",
            Commands if self.job_count() != 0 => "Commands",
            Commands => "Command history",
            Discard => "Discard memory-only conversation?",
            Question(_) => return "Question".into(),
            Review(_) => return "Review".into(),
            Job { .. } => "Command controls",
            ControlInput => return "Send input".into(),
            Changes => "Recorded edits and writes",
            Prompts => "Prompt history",
            Templates => "Prompt templates",
        };
        let mut title = if self.screen.loading() {
            format!("{title} (loading)")
        } else if let Some((i, n)) = self.picker.position() {
            if matches!(&self.screen, Sessions(b) if b.window.has_more_row()) {
                let shown = n - 1;
                if i > shown {
                    format!("{title} ({shown} shown)")
                } else {
                    format!("{title} ({i}/{shown} shown)")
                }
            } else {
                format!("{title} ({i}/{n})")
            }
        } else {
            title.into()
        };
        match &self.screen {
            Sessions(browser) => title.push_str(if browser.window.newest {
                " · Newest created"
            } else {
                " · Recent activity"
            }),
            Models(browser) => {
                if let Some(provider) = &browser.filter {
                    title.push_str(" · ");
                    title.push_str(provider);
                }
            }
            _ => {}
        }
        title
    }

    pub(in crate::app) fn requires_detail(&self) -> bool {
        matches!(self.screen, ControlInput | Job { .. } | Handoff(_)) || self.staged().is_some()
    }

    pub fn description(&self, room: u16) -> Option<&str> {
        self.screen
            .detail(room)
            .or_else(|| match &self.picker.selected()?.id {
                Choice::Setting(setting) => Some(setting.description()),
                Choice::PublishedChange { context, .. } if !context.is_empty() => Some(context),
                _ => None,
            })
    }

    pub fn empty_text(&self) -> &'static str {
        let empty = self.all_rows.is_empty();
        let browsing = self.query.trim().is_empty();
        match &self.screen {
            Models(b) if b.failed() => "Model list unavailable",
            Models(_) | Scoped(_) if self.screen.loading() => "Discovering models…",
            Tree { loading: true } => "Loading session tree…",
            Sessions(b) if b.loading() && !empty && !browsing => "Searching older sessions…",
            Sessions(b) if b.loading() => "Loading sessions…",
            Models(b)
                if self.query.trim().eq_ignore_ascii_case("antigravity")
                    && !b.models.agents.contains("antigravity") =>
            {
                "Set up Antigravity with /agent"
            }
            Models(_) if browsing => "No models configured",
            Scoped(_) if empty => "No models configured · Use /providers",
            Sessions(b) if b.named_only && browsing => "No named sessions · Ctrl+N to show all",
            Job { .. } => "Command unavailable",
            Commands if empty => "No shell commands recorded",
            Prompts if empty => "No prompts yet",
            Templates if empty => "No templates · Add .ion/prompts/*.md and /reload",
            Sessions(_) if empty => "No saved sessions",
            _ => "No matches",
        }
    }

    pub(super) fn matching_rows(&self) -> Vec<PickerRow<Choice>> {
        let query = self.query.to_lowercase();
        self.all_rows
            .iter()
            .filter(|row| {
                query.is_empty()
                    || row.label.to_lowercase().contains(&query)
                    || matches!(&row.id, Choice::PublishedChange { context, .. }
                        if context.to_lowercase().contains(&query))
            })
            .cloned()
            .collect()
    }

    fn matching_settings(&self) -> Vec<PickerRow<Choice>> {
        if let Some(section) = super::Setting::section(&self.query) {
            return self
                .all_rows
                .iter()
                .filter(|row| matches!(row.id, Choice::Setting(s) if section.contains(&s)))
                .cloned()
                .collect();
        }
        let mut rows = self.matching_rows();
        if rows.is_empty() {
            let query = self.query.to_lowercase();
            rows.extend(
                self.all_rows
                    .iter()
                    .filter(|row| match row.id {
                        Choice::Setting(s) => s.description().to_lowercase().contains(&query),
                        _ => false,
                    })
                    .cloned(),
            );
        }
        rows
    }

    pub(in crate::app) fn filter(&mut self, mut preferred: Option<Choice>) {
        let rows = match &mut self.screen {
            Sessions(browser) => {
                browser.window.reset_query();
                self.update_sessions(0, preferred);
                return;
            }
            Prompts | Fork => super::prompts::filter(&self.all_rows, &self.query),
            Tree { .. } => super::navigation::filter_tree(&self.all_rows, &self.query),
            Models(browser) => {
                let rows = browser.matching_rows(&self.all_rows, &self.query);
                if self.query.trim().is_empty() {
                    preferred = preferred
                        .filter(|id| rows.iter().any(|row| &row.id == id))
                        .or_else(|| {
                            [self.active.as_ref(), browser.default_model.as_ref()]
                                .into_iter()
                                .flatten()
                                .find(|id| rows.iter().any(|r| r.available && &r.id == *id))
                                .cloned()
                        })
                        .or_else(|| {
                            rows.iter()
                                .find(|row| row.available)
                                .map(|row| row.id.clone())
                        });
                }
                rows
            }
            Scoped(browser) => {
                let rows = models::rank_in(&self.all_rows, &self.all_rows, &self.query);
                browser.models.measure_rows(&rows);
                rows
            }
            Settings => self.matching_settings(),
            _ => self.matching_rows(),
        };
        if matches!(self.screen, Fork) {
            self.picker.reset_last(rows);
        } else {
            self.picker.reset(rows, preferred.as_ref());
        }
    }

    pub(super) fn query_changed(&mut self) {
        self.navigated = false;
        let preferred = match &mut self.screen {
            Question(_) | ControlInput => {
                self.warning = None;
                self.picker.key(Key::Home);
                self.picker.invalidate_paint();
                return;
            }
            Models(_)
            | Scoped(_)
            | Prompts
            | Templates
            | Fork
            | Tree { .. }
            | Changes
            | Commands => None,
            Agents | ModelProvider | Providers | Sessions(_) | Login | Logout
                if !self.query.trim().is_empty() =>
            {
                None
            }
            _ => self.picker.selected().map(|row| row.id.clone()),
        };
        self.filter(preferred);
    }

    /// Only a real edit can clear a rejected reply, stdin line or filter.
    pub fn paste(&mut self, text: &str) -> bool {
        let before = self.query.len();
        self.append(text);
        if self.query.len() == before {
            return false;
        }
        self.query_changed();
        true
    }

    fn append(&mut self, text: &str) {
        if matches!(self.screen, Review(_)) {
            self.picker.clear_selection();
        }
        if !self.filterable() {
            return;
        }
        if matches!(self.screen, ControlInput) {
            let max = 65535; // reserve a byte for the newline
            if text.chars().any(char::is_control) || self.query.len() + text.len() > max {
                self.warning = Some(format!("Enter one line up to {max} bytes"));
                return;
            }
            self.query.push_str(text);
            return;
        }
        const MAX: usize = 4096;
        let before = self.query.len();
        if matches!(self.screen, Question(_)) {
            let error = if text.len() > MAX - before {
                Some("Reply exceeds 4096 bytes")
            } else if text.chars().any(char::is_control) {
                Some("Reply needs one line without tabs or controls")
            } else {
                None
            };
            if let Some(error) = error {
                self.picker.key(Key::Home);
                self.warning = Some(format!("{error} · edit before sending"));
            } else {
                self.query.push_str(text);
            }
            return;
        }
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                chars.next_if_eq(&'\n');
            }
            let c = if c.is_whitespace() { ' ' } else { c };
            if c.is_control() {
                continue;
            }
            if self.query.len() + c.len_utf8() > MAX {
                break;
            }
            self.query.push(c);
        }
    }

    pub(in crate::app) fn navigate(
        &mut self,
        move_picker: impl FnOnce(&mut crate::Picker<Choice>),
    ) {
        let before = self.picker.position();
        move_picker(&mut self.picker);
        self.navigated |= before != self.picker.position();
    }

    pub(super) fn input(&mut self, key: Key) {
        let before = self.query.len();
        match key {
            Key::Char(c) if self.filterable() && !c.is_control() => {
                self.paste(c.encode_utf8(&mut [0; 4]));
                return;
            }
            Key::Backspace if self.filterable() => {
                backspace(&mut self.query);
            }
            CLEAR if self.filterable() => self.query.clear(),
            Key::Ctrl('w') if self.filterable() => {
                // Keep the picker's whitespace-delimited words, but don't
                // split a cluster containing a space and a combining mark.
                let space = |(_, g): &(usize, &str)| g.contains(char::is_whitespace);
                let n = self
                    .query
                    .grapheme_indices(true)
                    .rev()
                    .skip_while(space)
                    .skip_while(|g| !space(g))
                    .find(|g| !space(g))
                    .map_or(0, |(i, g)| i + g.len());
                self.query.truncate(n);
            }
            _ => self.navigate(|picker| {
                picker.key(key);
            }),
        }
        if self.query.len() != before {
            self.query_changed();
        }
    }
}
