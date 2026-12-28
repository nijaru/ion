use crate::app::keys::*;

use super::{
    Action, Choice, Key, Menu, MenuScreen, PickerRow, Preference, Setting, TuiApp, models, prompts,
    scoped::{ListEdit, ScopeEdit},
    sessions::SessionOp,
};

enum Binding {
    Confirm(Activation),
    Close,
    Input(Key),
    Request(Key),
    Scroll(isize),
    ToggleThinking,
    EditList,
    RetryModels,
    Providers,
    FilterProvider,
    Preview(Key),
    Session(SessionOp),
}

enum Activation {
    Select(Selection),
    Respond,
    Setting(Option<bool>),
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
    // Input batching, repeat admission and dispatch all use this binding. Only
    // confirmations may act on a row, including secondary actions like Right.
    fn binding(&self, key: Key) -> Binding {
        use Activation::*;
        use Binding::Confirm;
        use MenuScreen::*;
        // A space inside a filter like "web search" is never permission to edit.
        let toggle = key == ACCEPT || (key == Key::Char(' ') && self.query.is_empty());
        match (&self.screen, key) {
            (Question(_) | Review(_), ACCEPT) => Confirm(Respond),
            (Question(_) | Review(_), _) => Binding::Request(key),
            (_, BACK) if self.filtered() => Binding::Input(CLEAR),
            (_, BACK | CANCEL) | (ModelProvider, SCOPE | PROVIDER) => Binding::Close,

            (Handoff(_), Key::Tab | Key::PageUp | Key::PageDown) => Binding::Preview(key),
            (Agents, Key::Right) if matches!(self.picker.selected().map(|r| &r.id), Some(Choice::Agent(id)) if id != "ion") => {
                Confirm(Select(Selection::Options))
            }
            (Settings, THINKING) => Binding::ToggleThinking,
            (Settings, OFF) => Confirm(Setting(Some(false))),
            (Settings, ON) => Confirm(Setting(Some(true))),
            (Settings, _) if toggle => Confirm(Setting(None)),
            (Scoped(_), _) if toggle => Confirm(Scope(ScopeEdit::Model(ListEdit::Toggle))),
            (Scoped(_), ALL) => Confirm(Scope(ScopeEdit::All)),
            (Scoped(_), CLEAR_LIST) => Confirm(Scope(ScopeEdit::Clear)),
            (Scoped(_), PROVIDER) => Confirm(Scope(ScopeEdit::Provider)),
            (Scoped(_), MOVE_UP) => Confirm(Scope(ScopeEdit::Model(ListEdit::MoveUp))),
            (Scoped(_), MOVE_DOWN) => Confirm(Scope(ScopeEdit::Model(ListEdit::MoveDown))),
            (Scoped(_), SAVE) => Confirm(SaveScope),

            (Models(b), MODELS) if b.failed() => Binding::RetryModels,
            (Models(b), _) if b.failed() => Binding::Input(key),
            (Models(_), FAVORITE) => Confirm(Favorite(ListEdit::Toggle)),
            (Models(_), MOVE_UP) => Confirm(Favorite(ListEdit::MoveUp)),
            (Models(_), MOVE_DOWN) => Confirm(Favorite(ListEdit::MoveDown)),
            (Models(_), EDIT_LIST) => Binding::EditList,
            (Models(_), PROVIDERS) => Binding::Providers,
            (Models(_), SCOPE | PROVIDER) => Binding::FilterProvider,
            (Models(_), Key::Right) => Confirm(Select(Selection::Options)),
            (Models(_) | Thinking | Speed, SAVE) => Confirm(Select(Selection::Save)),
            (Thinking, Key::Backspace) if self.staged().is_none() => {
                Confirm(Select(Selection::RemoveDefault))
            }

            (Sessions(_), SORT) => Binding::Session(SessionOp::Sort),
            (Sessions(_), NAMED) => Binding::Session(SessionOp::Named),
            (Sessions(_), PATH) => Binding::Session(SessionOp::Path),
            (Sessions(_), SCOPE) => Binding::Session(SessionOp::Scope),
            (Prompts, OLDER) => Binding::Scroll(1),
            (Prompts, NEWER) => Binding::Scroll(-1),
            (Changes, REVISE) => Confirm(Select(Selection::Revise)),
            (_, ACCEPT) => Confirm(Select(Selection::Accept)),
            _ => Binding::Input(key),
        }
    }

    pub(in crate::app) fn confirming(&self, key: Key) -> bool {
        matches!(self.binding(key), Binding::Confirm(_))
    }

    pub(in crate::app) fn repeatable(&self, key: Key) -> bool {
        self.filterable()
            && matches!(key, Key::Char(_) | Key::Backspace | Key::Ctrl('w'))
            && matches!(self.binding(key), Binding::Input(_) | Binding::Request(_))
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
        let binding = menu.binding(key);
        if !matches!(binding, Binding::ToggleThinking)
            && !matches!(&menu.screen, MenuScreen::Models(b) if b.failed())
            && matches!(
                menu.screen,
                MenuScreen::Settings
                    | MenuScreen::Models(_)
                    | MenuScreen::Scoped(_)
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
                }
            }
            Binding::Input(key) => menu.input(key),
            Binding::Scroll(delta) => menu.picker.scroll_by(delta),
            Binding::Close => {
                self.session.menu = menu.parent.take().map(|mut parent| {
                    parent.picker.invalidate_paint();
                    if let MenuScreen::Models(browser) = &mut parent.screen {
                        browser.restore();
                    }
                    *parent
                });
            }
            Binding::RetryModels => {
                if let MenuScreen::Models(browser) = &mut menu.screen {
                    browser.retry();
                    menu.warning = None;
                }
            }
            Binding::EditList => self.session.actions.push_back(Action::ScopedModels),
            Binding::FilterProvider => self.choose_model_provider(),
            Binding::Providers => {
                // Browsing a provider already has a provider list above it.
                if let Some(mut manage) = menu.parent.take() {
                    self.session.menu = manage.parent.take().map(|mut parent| {
                        parent.picker.invalidate_paint();
                        *parent
                    });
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
        if matches!(activation, Activation::SaveScope) {
            self.session.actions.extend(menu.save_scope());
            return;
        }
        let row = menu.picker.painted_selection();
        if row.is_none() && menu.picker.selected().is_some() {
            return;
        }
        // Lists may include offline IDs and settings can explain a locked row.
        // Only ordinary selection requires an available target.
        let available = row.is_some_and(|row| row.available);
        match (activation, row.map(|row| row.id.clone())) {
            (Activation::Scope(edit), selected) => {
                menu.edit_scope(edit, selected, &mut self.session.model_scope);
            }
            (Activation::Favorite(edit), Some(Choice::Model(id))) => {
                self.session.actions.extend(menu.favorite(edit, &id));
            }
            (Activation::Setting(requested), Some(Choice::Setting(setting))) => {
                self.change_setting(setting, requested);
            }
            (Activation::Respond, Some(choice)) => self.respond(choice),
            (Activation::Select(select), Some(choice)) if available => {
                self.select_choice(choice, select);
            }
            _ => {}
        }
    }

    fn select_choice(&mut self, choice: Choice, select: Selection) {
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        if matches!(menu.screen, MenuScreen::Help | MenuScreen::SessionInfo) {
            return;
        }
        let save = select == Selection::Save;
        let action = match choice {
            Choice::Agents => Action::Agents,
            Choice::Agent(id) if select == Selection::Options => return self.manage_agent(id),
            Choice::Agent(id) => Action::Agent(id),
            Choice::ConfigureAgent(id, change) => Action::ConfigureAgent(id, change),
            Choice::Continue | Choice::StartEmpty => {
                let MenuScreen::Handoff(h) = &menu.screen else {
                    return;
                };
                Action::Handoff(
                    h.target.clone(),
                    (choice == Choice::Continue).then(|| h.excerpt.clone()),
                )
            }
            Choice::History => {
                self.session.menu = None;
                self.set_mode(crate::Mode::Viewer);
                return;
            }
            Choice::ModelProvider(provider) => {
                if let Some(mut parent) = menu.parent.take() {
                    parent.filter_provider(provider);
                    self.session.menu = Some(*parent);
                }
                return;
            }
            Choice::Model(id) => {
                let effort = models::resolve(&menu.all_rows, &menu.query).effort;
                let pinned = matches!(menu.screen.default_model(), Some(Choice::Model(default)) if *default == id);
                if select == Selection::Options {
                    self.model_options(id, effort, pinned);
                    return;
                }
                Action::Model {
                    id,
                    effort,
                    save: models::model_save(save, pinned),
                    // Let the host resolve the route's saved speed, as for /model ID.
                    fast: None,
                }
            }
            Choice::Pick(mut pick) => {
                pick.save |= save;
                self.finish_pick(pick);
                return;
            }
            Choice::Thinking(level)
                if matches!(select, Selection::Save | Selection::RemoveDefault) =>
            {
                let saved = self.session.snapshot.meta.marks_default(level);
                match level {
                    Some(_) if save && !saved => {
                        self.session.actions.push_back(Action::SaveThinking(level))
                    }
                    _ if !save && saved => {
                        self.session.actions.push_back(Action::SaveThinking(None))
                    }
                    _ => {}
                }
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
            Choice::Discard(target) => target.map_or(Action::New, Action::Switch),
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
                return self.open_menu(MenuScreen::Job { id, detail: None }, vec![], None);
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
                return self.open_menu(MenuScreen::ControlInput, vec![row], None);
            }
            Choice::SendLine(_) if menu.warning.is_some() || menu.query.is_empty() => return,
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
                self.set_mode(crate::Mode::Viewer);
                let header = self.session.transcript.operator_source(id).unwrap_or(id);
                self.session.viewport.focus_item(header);
                self.open_selected_log(id);
                return;
            }
            Choice::Change(id) => return self.open_change(id, select == Selection::Revise),
            Choice::Recall(recall) => {
                self.session.menu = None;
                if !self.ui.composer.recall_entry(recall.entry.clone()) {
                    self.ui.status = Some(prompts::EDITED_RECALL.into());
                }
                self.dismiss_complete();
                return;
            }
            Choice::Shortcut(_) | Choice::Setting(_) => return,
        };
        // Keep the line in its own editor until admission, never the prompt.
        if !action.sends_line() {
            self.session.menu = None;
        }
        self.session.actions.push_back(action);
    }
}
