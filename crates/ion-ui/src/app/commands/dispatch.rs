use crate::app::keys::*;

use super::{
    Action, Choice, Key, Menu, MenuScreen, PickerRow, Preference, Setting, TuiApp, models, prompts,
    scoped::{ListEdit, ScopeEdit},
    sessions::SessionOp,
    settings::SearchEdit,
};

enum Binding {
    Confirm(Activation),
    Close,
    Input(Key),
    Request(Key),
    Scroll(isize),
    ToggleThinking,
    EditList,
    ExplainList,
    RetryModels,
    Providers,
    FilterProvider,
    Preview(Key),
    Session(SessionOp),
}

enum Activation {
    Select(Selection),
    CycleEffort,
    Adjacent(ion_session::ItemId),
    Respond,
    Setting(Option<bool>),
    Search(SearchEdit),
    Favorite(ListEdit),
    Scope(ScopeEdit),
    SaveScope,
}

#[derive(PartialEq, Eq)]
enum Selection {
    Accept,
    Options,
    Save,
    RemoveDefault,
    Revise,
}

impl Menu {
    pub(in crate::app) fn available_choice(&self) -> Option<&Choice> {
        self.picker
            .selected()
            .filter(|row| row.available)
            .map(|row| &row.id)
    }

    // Input batching, repeat admission and dispatch all use this binding. Only
    // confirmations may act on a row, including secondary actions like Right.
    fn binding(&self, key: Key, meta: crate::ModelMeta) -> Binding {
        use Activation::*;
        use Binding::Confirm;
        use MenuScreen::*;
        let selected = self.picker.selected();
        let choice = self.available_choice();
        // A space inside a filter like "web search" is never permission to edit.
        let toggle = key == ACCEPT || (key == Key::Char(' ') && self.query.is_empty());
        match (&self.screen, key) {
            (Question(_) | Review(_), ACCEPT) => Confirm(Respond),
            (Question(_) | Review(_), _) => Binding::Request(key),
            (_, BACK) if self.filtered() => Binding::Input(CLEAR),
            (_, BACK | CANCEL) | (ModelProvider, SCOPE | PROVIDER) => Binding::Close,

            (Handoff(_), Key::Tab | Key::PageUp | Key::PageDown) => Binding::Preview(key),
            (Agents, Key::Right) if matches!(choice, Some(Choice::Agent(id, _)) if id != "ion") => {
                Confirm(Select(Selection::Options))
            }
            (Settings, THINKING) => Binding::ToggleThinking,
            (Settings, _) if choice.is_none() => Binding::Input(key),
            (Settings, _)
                if matches!(
                    choice,
                    Some(Choice::Setting(super::Setting::SearchProviders))
                ) =>
            {
                if toggle || key == ON {
                    Confirm(Setting(None))
                } else {
                    Binding::Input(key)
                }
            }
            (SearchProviders(_), SAVE) => Confirm(Search(SearchEdit::Save)),
            (SearchProviders(draft), _) if toggle || matches!(key, MOVE_UP | MOVE_DOWN) => {
                let Some(Choice::SearchRoute(route)) = choice else {
                    return Binding::Input(key);
                };
                let edit = match (key, draft.iter().position(|r| r == route)) {
                    (MOVE_UP, Some(i)) if i > 0 => SearchEdit::Swap(i, i - 1),
                    (MOVE_DOWN, Some(i)) if i + 1 < draft.len() => SearchEdit::Swap(i, i + 1),
                    (MOVE_UP | MOVE_DOWN, _) => return Binding::Input(key),
                    (_, Some(i)) => SearchEdit::Remove(i),
                    (_, None) => SearchEdit::Add,
                };
                Confirm(Search(edit))
            }
            (Settings, OFF) => Confirm(Setting(Some(false))),
            (Settings, ON) => Confirm(Setting(Some(true))),
            (Settings, _) if toggle => Confirm(Setting(None)),
            (Scoped(_), SAVE) => Confirm(SaveScope),
            (Scoped(_), _) if selected.is_none() => Binding::Input(key),
            (Scoped(_), _) if toggle => Confirm(Scope(ScopeEdit::Model(ListEdit::Toggle))),
            (Scoped(_), ALL) => Confirm(Scope(ScopeEdit::All)),
            (Scoped(_), CLEAR_LIST) => Confirm(Scope(ScopeEdit::Clear)),
            (Scoped(_), PROVIDER) => Confirm(Scope(ScopeEdit::Provider)),
            (Scoped(_), MOVE_UP | MOVE_DOWN) => {
                let Some(Choice::Model(id)) = selected.map(|row| &row.id) else {
                    return Binding::Input(key);
                };
                self.reorder_visible(id, key == MOVE_UP)
                    .map_or(Binding::Input(key), |edit| {
                        Confirm(Scope(ScopeEdit::Model(edit)))
                    })
            }

            (Models(_), PROVIDERS) => Binding::Providers,
            (Models(b), RETRY_MODELS) if b.failed() => Binding::RetryModels,
            (Models(b), _) if b.failed() => Binding::Input(key),
            (Models(_), FAVORITE | MOVE_UP | MOVE_DOWN) => {
                let Some(Choice::Model(id)) = selected.map(|row| &row.id) else {
                    return Binding::Input(key);
                };
                if self.favorite_list(id).is_none() {
                    return Binding::ExplainList;
                }
                if key == FAVORITE {
                    Confirm(Favorite(ListEdit::Toggle))
                } else {
                    self.reorder_visible(id, key == MOVE_UP)
                        .map_or(Binding::Input(key), |edit| Confirm(Favorite(edit)))
                }
            }
            (Models(_), EDIT_LIST) => Binding::EditList,
            (Models(_), SCOPE | PROVIDER) => Binding::FilterProvider,
            (Models(b), ACCEPT | Key::Right) if matches!(choice, Some(Choice::Model(id)) if b.offer_options(id, key == Key::Right)) => {
                Confirm(Select(Selection::Options))
            }
            (Thinking, EFFORT) if matches!(choice, Some(Choice::Thinking(_))) => {
                if self.navigated {
                    Confirm(Select(Selection::Accept))
                } else {
                    Confirm(CycleEffort)
                }
            }
            (Thinking, Key::Backspace) if matches!(choice, Some(Choice::Thinking(level)) if super::marks_default(meta, *level)) => {
                Confirm(Select(Selection::RemoveDefault))
            }
            (Thinking, SAVE) if matches!(choice, Some(Choice::Thinking(Some(level))) if !super::marks_default(meta, Some(*level))) => {
                Confirm(Select(Selection::Save))
            }
            (Models(_) | Thinking | Speed, SAVE)
                if matches!(
                    choice,
                    Some(Choice::Model(_) | Choice::Pick(_) | Choice::Speed(_))
                ) =>
            {
                Confirm(Select(Selection::Save))
            }

            (Sessions(_), SORT) => Binding::Session(SessionOp::Sort),
            (Sessions(_), NAMED) => Binding::Session(SessionOp::Named),
            (Sessions(_), PATH) if matches!(choice, Some(Choice::Session(_))) => {
                Binding::Session(SessionOp::Path)
            }
            (Sessions(_), SCOPE) => Binding::Session(SessionOp::Scope),
            (Prompts, OLDER) if self.picker.position().is_some_and(|(i, n)| i < n) => {
                Binding::Scroll(1)
            }
            (Prompts, NEWER) if self.picker.position().is_some_and(|(i, _)| i > 1) => {
                Binding::Scroll(-1)
            }
            (Changes, REVISE | Key::Left | Key::Right) => match (key, choice) {
                (REVISE, Some(Choice::PublishedChange { .. })) => {
                    Confirm(Select(Selection::Revise))
                }
                (
                    Key::Left,
                    Some(Choice::PublishedChange {
                        before: Some(id), ..
                    }),
                )
                | (
                    Key::Right,
                    Some(Choice::PublishedChange {
                        after: Some(id), ..
                    }),
                ) => Confirm(Adjacent(*id)),
                _ => Binding::Input(key),
            },
            (Help | SessionInfo, ACCEPT) => Binding::Input(key),
            (_, ACCEPT) if choice.is_some() => Confirm(Select(Selection::Accept)),
            _ => Binding::Input(key),
        }
    }

    // A footer can omit a binding for space, but cannot invent one. Resolve
    // the action first, including keys whose meaning changes with the item.
    pub(in crate::app) fn shortcut(
        &self,
        key: Key,
        meta: crate::ModelMeta,
    ) -> Option<&'static str> {
        use Activation::*;
        use Binding::*;
        Some(match self.binding(key, meta) {
            Input(CLEAR) if key == BACK => "clear",
            Request(BACK | CANCEL) => "park",
            Input(_) | Request(_) | ExplainList => return None,
            Close if matches!(self.screen, MenuScreen::Handoff(_)) => "cancel",
            Close if self.parent.is_some() => "back",
            Close => "close",
            Preview(Key::Tab) if matches!(&self.screen, MenuScreen::Handoff(h) if h.view.is_some()) => {
                "hide"
            }
            Preview(Key::Tab) => "preview",
            Preview(_) => "scroll",
            Scroll(1) => "older",
            Scroll(_) => "newer",
            ToggleThinking => "thinking",
            EditList => "edit list",
            RetryModels => "retry",
            Providers => "providers",
            FilterProvider => "provider",
            Session(SessionOp::Sort) => "sort",
            Session(SessionOp::Scope) => "scope",
            Session(SessionOp::Named) => "named",
            Session(SessionOp::Path) => "path",
            Confirm(action) => match action {
                Respond => "confirm",
                CycleEffort => "cycle",
                Adjacent(_) if key == Key::Left => "bash before",
                Adjacent(_) => "bash after",
                Search(SearchEdit::Save) => "save",
                Search(SearchEdit::Swap(..)) => "reorder",
                Search(SearchEdit::Remove(_)) => "remove",
                Search(SearchEdit::Add) => "add",
                Setting(None)
                    if matches!(
                        self.available_choice(),
                        Some(Choice::Setting(super::Setting::SearchProviders))
                    ) =>
                {
                    "edit"
                }
                Setting(Some(false)) => "off",
                Setting(Some(true)) => "on",
                Setting(None) | Scope(ScopeEdit::Model(ListEdit::Toggle)) => "toggle",
                Scope(ScopeEdit::All) => "all",
                Scope(ScopeEdit::Clear) => "clear",
                Scope(ScopeEdit::Provider) => "provider",
                SaveScope => "save",
                Favorite(ListEdit::Toggle) => {
                    let Choice::Model(id) = &self.picker.selected()?.id else {
                        return None;
                    };
                    if self.favorite_list(id)?.contains(id) {
                        "unfavorite"
                    } else {
                        "favorite"
                    }
                }
                Favorite(_) | Scope(ScopeEdit::Model(_)) => "reorder",
                Select(Selection::Options) if matches!(self.screen, MenuScreen::Agents) => "manage",
                Select(Selection::Options) => "options",
                Select(Selection::Revise) => "revise",
                Select(Selection::RemoveDefault) => "remove default",
                Select(Selection::Save) => match &self.picker.selected()?.id {
                    Choice::Thinking(_) | Choice::Speed(_) => "save default",
                    Choice::Model(id) | Choice::Pick(models::Pick { id, .. })
                        if Some(id.as_str()) == self.model_default() =>
                    {
                        "unpin default"
                    }
                    _ => "pin default",
                },
                Select(Selection::Accept) => self.enter_label()?,
            },
        })
    }

    pub(in crate::app) fn confirming(&self, key: Key, meta: crate::ModelMeta) -> bool {
        matches!(self.binding(key, meta), Binding::Confirm(_))
    }

    pub(in crate::app) fn repeatable(&self, key: Key, meta: crate::ModelMeta) -> bool {
        self.filterable()
            && matches!(key, Key::Char(_) | Key::Backspace | Key::Ctrl('w'))
            && matches!(
                self.binding(key, meta),
                Binding::Input(_) | Binding::Request(_)
            )
    }
}

impl TuiApp {
    pub(in crate::app) fn menu_key(&mut self, key: Key) -> bool {
        if matches!(key, Key::PageUp | Key::PageDown) {
            self.prepare_picker_page();
        }
        let Some(menu) = &mut self.session.menu else {
            return false;
        };
        let binding = menu.binding(key, self.session.snapshot.meta);
        // Check before clearing feedback: the previous action may have armed
        // a confirmation whose warning hasn't reached the terminal yet.
        if matches!(binding, Binding::Confirm(_)) && !menu.picker.presented() {
            return true;
        }
        if !matches!(binding, Binding::ToggleThinking)
            && !matches!(&menu.screen, MenuScreen::Models(b) if b.failed())
            && matches!(
                menu.screen,
                MenuScreen::Settings
                    | MenuScreen::SearchProviders(_)
                    | MenuScreen::Models(_)
                    | MenuScreen::Scoped(_)
                    | MenuScreen::Thinking
                    | MenuScreen::Speed
                    | MenuScreen::Agents
            )
        {
            self.ui.status = None;
            menu.warning = None;
        }
        if !matches!(binding, Binding::Confirm(Activation::SaveScope)) {
            menu.cancel_scope_save();
        }
        match binding {
            Binding::Confirm(confirm) => self.confirm_menu(confirm),
            Binding::Request(key) => self.request_input(key),
            Binding::Preview(key) => {
                if let MenuScreen::Handoff(h) = &mut menu.screen {
                    h.preview(key, self.ui.size.0);
                    menu.picker.invalidate_paint();
                }
            }
            Binding::Input(key) => menu.input(key),
            Binding::Scroll(delta) => menu.picker.scroll_by(delta),
            Binding::Close => {
                self.return_menu();
            }
            Binding::RetryModels => {
                if let MenuScreen::Models(browser) = &mut menu.screen {
                    browser.retry();
                    menu.warning = None;
                }
            }
            Binding::EditList => self.session.actions.push_back(Action::ScopedModels),
            Binding::ExplainList => {
                menu.warning = Some(format!(
                    "Use {} to edit overrides or patterns",
                    label(EDIT_LIST)
                ))
            }
            Binding::FilterProvider => self.choose_model_provider(),
            Binding::Providers => {
                if menu.return_to_providers() {
                    return true;
                }
                let preferred = if menu.query.is_empty()
                    && self
                        .session
                        .snapshot
                        .settings
                        .as_ref()
                        .is_some_and(|s| !s.model_available)
                {
                    None
                } else {
                    menu.provider_id()
                };
                self.session.actions.push_back(Action::Providers(preferred));
            }
            Binding::Session(op) => self.session_op(op),
            Binding::ToggleThinking => {
                self.change_setting(Setting::Ui(Preference::ShowThinking), None)
            }
        }
        true
    }

    fn confirm_menu(&mut self, activation: Activation) {
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        // Saving the draft is a batch barrier, not an action on the cursor.
        // It remains possible even when the current search has no matches.
        if let Activation::Search(edit) = activation {
            return self.edit_search(edit);
        }
        if matches!(activation, Activation::SaveScope) {
            self.session.actions.extend(menu.save_scope());
            return;
        }
        let Some(row) = menu.picker.selected() else {
            return;
        };
        match (activation, row.id.clone()) {
            (Activation::Scope(edit), Choice::Model(id)) => {
                menu.edit_scope(edit, id, &mut self.session.model_scope);
            }
            (Activation::Favorite(edit), Choice::Model(id)) => {
                self.session.actions.extend(menu.favorite(edit, &id));
            }
            (Activation::Setting(requested), Choice::Setting(setting)) => {
                self.change_setting(setting, requested);
            }
            (Activation::Respond, choice) => self.respond(choice),
            (Activation::CycleEffort, _) => {
                // The one-based position is the next row's zero-based index.
                if let Some((position, count)) = menu.picker.position() {
                    let next = menu.picker.rows()[position % count].id.clone();
                    self.select_choice(next, Selection::Accept);
                }
            }
            (Activation::Adjacent(id), _) => self.inspect_command(id),
            (Activation::Select(select), choice) => {
                self.select_choice(choice, select);
            }
            _ => {}
        }
    }

    fn select_choice(&mut self, choice: Choice, select: Selection) {
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        let save = select == Selection::Save;
        let action = match choice {
            Choice::Agents => {
                self.session.actions.push_back(Action::Agents);
                return;
            }
            Choice::Agent(id, Some(owner)) if select == Selection::Options => {
                return self.manage_agent(id, owner);
            }
            Choice::Agent(id, owner) => Action::Agent(id, owner.map(|p| p.owner)),
            Choice::ConfigureAgent(id, change, expected) => {
                Action::ConfigureAgent(id, change, expected)
            }
            Choice::Continue | Choice::StartEmpty => {
                let MenuScreen::Handoff(h) = &menu.screen else {
                    return;
                };
                Action::Navigate(crate::Navigation::Handoff(
                    h.target.clone(),
                    (choice == Choice::Continue).then(|| h.excerpt.clone()),
                ))
            }
            Choice::History => {
                self.session.menu = None;
                self.set_mode(crate::Mode::Viewer);
                return;
            }
            Choice::ModelProvider(provider) => {
                if let Some(parent) = self.return_menu() {
                    parent.filter_provider(provider);
                }
                return;
            }
            Choice::Model(id) | Choice::Pick(models::Pick { id, .. }) if save => {
                self.session.actions.push_back(Action::SaveDefaultModel {
                    id,
                    before: menu.model_default().map(str::to_owned),
                });
                return;
            }
            Choice::Model(id) => {
                let effort = models::resolve(&menu.all_rows, &menu.query).effort;
                if select == Selection::Options {
                    self.model_options(id, effort);
                    return;
                }
                Action::Model {
                    id,
                    owner: menu.selected_owner(),
                    options: crate::ModelOptions {
                        effort: crate::EffortChoice::from_override(effort),
                        save: crate::ModelSave::Remember,
                        fast: None,
                    },
                }
            }
            Choice::Speed(fast) if save => {
                self.session.actions.push_back(Action::SaveSpeed(fast));
                return;
            }
            Choice::Speed(fast) => {
                let Some(Choice::Model(id)) = self.current_model() else {
                    return;
                };
                let Some(settings) = self.session.snapshot.settings.as_ref() else {
                    return;
                };
                Action::Model {
                    id,
                    owner: crate::ExpectedOwner::from_peer(settings.peer_id.clone()),
                    options: crate::ModelOptions {
                        fast: Some(fast),
                        effort: crate::EffortChoice::Exact(settings.effort),
                        save: crate::ModelSave::Temporary,
                    },
                }
            }
            Choice::Pick(pick) => {
                self.finish_pick(pick);
                return;
            }
            Choice::Thinking(level)
                if matches!(select, Selection::Save | Selection::RemoveDefault) =>
            {
                self.session
                    .actions
                    .push_back(Action::SaveThinking(if save { level } else { None }));
                return;
            }
            Choice::Thinking(level) => Action::Think(level),
            Choice::Session(id) => {
                self.session.menu = None;
                self.switch_to(Some(id));
                return;
            }
            Choice::Stay => {
                self.session.menu = None;
                return;
            }
            Choice::Discard(target) => {
                Action::DiscardAndNavigate(std::sync::Arc::unwrap_or_clone(target))
            }
            Choice::Reply | Choice::Decline | Choice::Deny | Choice::Allow => {
                return;
            }
            Choice::Navigate(target) => std::sync::Arc::unwrap_or_clone(target).select(),
            Choice::MoreSessions => return menu.more_sessions(),
            Choice::Provider(provider) => return self.manage_provider(provider),
            Choice::Browse(id) => return self.browse_provider(id),
            Choice::Connect(id) => Action::Login {
                provider: id,
                browse: true,
            },
            Choice::AddProvider => Action::AddProvider,
            Choice::Login(id) => Action::Login {
                provider: id,
                browse: false,
            },
            Choice::Logout(id) => Action::Logout(id),
            Choice::Job(id) => {
                return self.push_menu(MenuScreen::Job { id, detail: None }, vec![], None);
            }
            Choice::SendLine(_) if !matches!(menu.screen, MenuScreen::ControlInput) => {
                // Keep the typed target on the confirmation row, separate from
                // the prompt and its recall, even if the roster changes.
                let target = menu.target_label().unwrap_or("Unavailable");
                let row = PickerRow {
                    id: choice,
                    label: target.to_owned(),
                    available: true,
                };
                self.ui.status = None;
                return self.push_menu(MenuScreen::ControlInput, vec![row], None);
            }
            Choice::SendLine(_) if menu.warning.is_some() => return,
            Choice::SendLine(id) => Action::Interact {
                id,
                input: Some(format!("{}\n", menu.query)),
            },
            Choice::CloseInput(id) => Action::Interact {
                id,
                input: Some(String::new()),
            },
            Choice::Collect(id) => Action::Interact { id, input: None },
            Choice::StopJob(id) => Action::StopJob(id),
            Choice::Command(id) => {
                self.session.menu = None;
                return self.inspect_command(id);
            }
            Choice::ReportedChange(id) | Choice::PublishedChange { id, .. } => {
                return self.open_change(id, select == Selection::Revise);
            }
            Choice::Template(name) => {
                // Taking a recalled /prompts may have uncovered a parked draft.
                if !self.ui.composer.suggest_command(format!("/{name} ")) {
                    menu.warning = Some(prompts::EDITED_RECALL.into());
                    return;
                }
                self.session.menu = None;
                self.dismiss_complete();
                return;
            }
            Choice::Recall(recall) => {
                self.session.menu = None;
                if !self.ui.composer.recall_entry(recall.entry.clone()) {
                    self.ui.status = Some(prompts::EDITED_RECALL.into());
                }
                self.dismiss_complete();
                return;
            }
            Choice::Shortcut(_) | Choice::Setting(_) | Choice::SearchRoute(_) => return,
        };
        // Keep the line in its own editor until admission, never the prompt.
        if !action.sends_line() {
            self.session.menu = None;
        }
        self.session.actions.push_back(action);
    }
}
