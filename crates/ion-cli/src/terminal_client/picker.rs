//! Modal choices and cooperative discovery shared with non-modal completion.
//! One retained scan joins before its replacement can start.
use super::editing::{self, Edit};
use super::model_scope::{ScopeEditor, ScopeSave, model_match_rank};
use super::paint::{Prepared, Visibility};
use crate::presentation_style::{Role, Theme};
use ratatui::text::Line;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use super::file_discovery::{MAX_ENTRIES, MAX_PATHS, discover};
use crate::display_text::{fit_line_with_status, push_wrapped};
#[cfg(test)]
use crate::keybindings::KeyBindings;
use crate::terminal_completion::FileScope;
use anyhow::{Context, Result};
use ion_ai::ModelRef;
use ion_app::{SessionBrowseEntry, SessionCatalog};
use ion_terminal::KeyEvent;
#[cfg(test)]
use ion_terminal::{KeyCode, Modifiers};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::navigation::{ForkPickerValue, session_items};
use super::session_search::{MessageSearch, SessionQuery, SessionSearch};

pub(super) enum PickerValue {
    Session {
        path: PathBuf,
        id: uuid::Uuid,
        updated: SystemTime,
        search: SessionSearch,
    },
    Model {
        route: ModelRef,
        ready: bool,
    },
    AddProvider,
    ProviderModels(String),
    DefaultModel(ModelRef),
    ScopeRow,
    SaveModelScope(ScopeSave),
    Reasoning(ion_ai::Reasoning),
    DefaultReasoning(ion_ai::Reasoning),
    Login(String),
    LogoutKey(String),
    Plan(super::plan::PlanRequest),
    PlanModel(std::sync::Arc<ion_app::ChatGptModels>, String, bool),
    RemoveAttachment {
        index: usize,
        baseline: u64,
    },
    LiveTool(ion_core::TranscriptActivityIdentity),
    CommittedTool(ion_core::TranscriptActivityIdentity),
    Setting(super::configuration::Setting),
    Themes,
    Theme(String),
    ThemeAction(super::theme_selection::ThemeAction),
    CompletionDelivery(ion_core::CompletionDelivery),
    Task(super::tasks::TaskChoice),
    Mcp(super::mcp::McpChoice),
    Fork {
        target: ForkPickerValue,
        search: MessageSearch,
    },
    KeepContext,
    Context {
        target: super::navigation::ContextPickerValue,
        search: MessageSearch,
    },
}

pub(super) struct PickerItem {
    pub label: String,
    pub detail: Option<String>,
    pub value: PickerValue,
}

impl PickerItem {
    fn session_rank(&self) -> Option<(SystemTime, uuid::Uuid, &std::path::Path)> {
        match &self.value {
            PickerValue::Session {
                updated, id, path, ..
            } => Some((*updated, *id, path)),
            _ => None,
        }
    }
}

pub(super) struct Picker {
    pub title: &'static str,
    pub query: String,
    pub selected: usize,
    pub items: Vec<PickerItem>,
}

impl Picker {
    fn is_reasoning(&self) -> bool {
        matches!(
            self.items.first().map(|item| &item.value),
            Some(PickerValue::Reasoning(_))
        )
    }

    pub fn is_theme(&self) -> bool {
        // Native theme preparation leaves an empty, but still owned, view.
        matches!(
            self.title,
            "Theme" | "Automatic theme" | "Light theme" | "Dark theme"
        )
    }

    pub fn matches(&self, named_only: bool, models: Option<&[ModelRef]>) -> Vec<usize> {
        let query = self.query.to_ascii_lowercase();
        let mut terms = None;
        let model_query = query.trim();
        let mut matching: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let matching = match &item.value {
                    PickerValue::Model { route: model, .. } if !named_only => {
                        return model_match_rank(model_query, model, &item.label)
                            .map(|rank| (index, rank));
                    }
                    PickerValue::Session { search, .. } => {
                        (!named_only || search.named())
                            && terms
                                .get_or_insert_with(|| SessionQuery::new(&self.query))
                                .matches(search)
                    }
                    PickerValue::Task(super::tasks::TaskChoice::Open(id)) => {
                        !named_only
                            && (item.label.to_ascii_lowercase().contains(&query)
                                || id.to_string().contains(&query))
                    }
                    PickerValue::Fork { search, .. } | PickerValue::Context { search, .. } => {
                        !named_only
                            && search.matches(
                                terms.get_or_insert_with(|| SessionQuery::new(&self.query)),
                            )
                    }
                    _ => !named_only && item.label.to_ascii_lowercase().contains(&query),
                };
                matching.then_some((index, 0))
            })
            .collect();
        if let Some(models) = models {
            // The scope orders configured models; the account route is a
            // separate explicit action, not part of that rotation.
            let plan_actions = matching.iter().copied().filter(|&(index, _)| {
                matches!(
                    &self.items[index].value,
                    PickerValue::Plan(_) | PickerValue::AddProvider
                )
            });
            matching = models.iter().filter_map(|identity| {
                matching.iter().copied().find(|&(index, _)| {
                    matches!(&self.items[index].value, PickerValue::Model { route, .. } if route == identity)
                })
            }).chain(plan_actions).collect();
        }
        if !model_query.is_empty() {
            matching.sort_by_key(|&(_, rank)| rank);
        }
        matching.into_iter().map(|(index, _)| index).collect()
    }
}

/// Startup and an idle live binding can choose a saved workspace.
#[derive(Clone)]
pub(super) enum SessionBrowser {
    Launch,
    Active(String),
}

#[derive(Clone)]
struct SessionRequest {
    catalog: SessionCatalog,
    browser: SessionBrowser,
    all_workspaces: bool,
}

#[derive(Clone)]
enum PickerRequest {
    Files(FileScope),
    Sessions(SessionRequest),
    Account(std::sync::Arc<ion_app::Host>, super::plan::PlanRequest),
}

impl PickerRequest {
    fn failure_label(&self) -> &'static str {
        match self {
            Self::Files(_) => "File discovery failed",
            Self::Sessions(_) => "Session discovery failed",
            Self::Account(..) => "ChatGPT account operation failed",
        }
    }
}

struct PickerJob {
    request: PickerRequest,
    stop: CancellationToken,
    task: JoinHandle<Result<PickerOutput>>,
    session_batches: Option<mpsc::Receiver<Vec<SessionBrowseEntry>>>,
}

pub(super) enum PickerOutput {
    Cancelled,
    Files { paths: Vec<String>, limited: bool },
    Sessions(Vec<SessionBrowseEntry>),
    AccountPicker(Box<Picker>, Option<String>),
    AccountNotice(String),
}

pub(super) struct ModelScope {
    pub identities: Vec<ModelRef>,
    pub scoped: bool,
}

#[derive(Default)]
pub(super) struct Pickers {
    active: Option<Picker>,
    // None follows the end of the query, including in newly opened pickers.
    query_cursor: Option<usize>,
    notice: Option<String>,
    visibility: Visibility<PickerCandidate>,
    // Page extent survives selection-only movement, not edits or geometry changes.
    viewport: Visibility<usize>,
    // A dismissed worker still owns its handle. New requests replace this single
    // waiting slot, never spawn another scan before the old one is joined.
    waiting: Option<PickerRequest>,
    job: Option<PickerJob>,
    // A scope-keyed metadata snapshot belongs to the current completion episode,
    // not a draft range. Only the editor derives replacement ranges.
    files: Option<(FileScope, Vec<String>)>,
    sessions: Option<SessionRequest>,
    // Presentation-only state; never captured by discovery jobs or persisted.
    named_only: bool,
    session_selection_moved: bool,
    pub(super) models: Option<ModelScope>,
    pub(super) save_model_default: bool,
    pub(super) scope_editor: Option<ScopeEditor>,
}

impl Pickers {
    fn matching(&self) -> Vec<usize> {
        self.active.as_ref().map_or_else(Vec::new, |picker| {
            if let Some(editor) = &self.scope_editor {
                return editor.matches(picker);
            }
            picker.matches(
                self.named_only,
                self.models
                    .as_ref()
                    .filter(|models| models.scoped)
                    .map(|models| models.identities.as_slice()),
            )
        })
    }

    pub fn active(&self) -> Option<&Picker> {
        self.active.as_ref()
    }

    pub fn query_cursor(&self) -> usize {
        self.active
            .as_ref()
            .map_or(0, |picker| self.query_cursor.unwrap_or(picker.query.len()))
    }

    pub fn take_active(&mut self) -> Option<Picker> {
        let active = self.active.take();
        self.close();
        active
    }

    pub fn selected_value(&self) -> Option<&PickerValue> {
        let picker = self.active.as_ref()?;
        let index = *self.matching().get(picker.selected)?;
        Some(&picker.items[index].value)
    }

    pub fn controls(&self, keys: &crate::keybindings::KeyBindings, width: usize) -> Vec<String> {
        use crate::keybindings::KeyAction;
        let Some(picker) = self.active.as_ref() else {
            return Vec::new();
        };
        if let Some(editor) = &self.scope_editor {
            return editor.controls(keys, width);
        }
        if self.account_busy() {
            return crate::display_text::pack_controls(
                &format!("{} cancel", keys.hint(KeyAction::Cancel)),
                width,
            );
        }
        let mut controls = format!(
            "{} {} · {} closes · {}/{} page",
            keys.hint(KeyAction::Confirm),
            if matches!(
                picker.items.first().map(|item| &item.value),
                Some(PickerValue::RemoveAttachment { .. })
            ) {
                "removes"
            } else {
                "select"
            },
            keys.hint(KeyAction::Cancel),
            keys.hint(KeyAction::SelectPageUp),
            keys.hint(KeyAction::SelectPageDown)
        );
        if self.save_model_default
            && matches!(
                self.selected_value(),
                Some(PickerValue::Model { .. } | PickerValue::PlanModel(..))
            )
        {
            controls.push_str(&format!(
                " · {} set as default",
                keys.hint(KeyAction::ScopeSave)
            ));
        }
        if picker.is_reasoning() && self.selected_value().is_some() {
            controls.push_str(&format!(
                " · {} set as default",
                keys.hint(KeyAction::ReasoningSave)
            ));
        }
        if picker
            .items
            .iter()
            .any(|item| matches!(item.value, PickerValue::Setting(_)))
        {
            controls.push_str(&format!(
                " · {} changes settings",
                keys.hint(KeyAction::Toggle)
            ));
        }
        if self.sessions.is_some() {
            controls.push_str(&format!(
                " · {}: {}",
                keys.hint(KeyAction::NamedSessions),
                if self.named_only {
                    "all Sessions"
                } else {
                    "named only"
                },
            ));
        }
        if let Some(models) = &self.models {
            controls.push_str(&format!(
                " · {}: {}",
                keys.hint(KeyAction::Scope),
                if models.scoped {
                    "all models"
                } else {
                    "scoped models"
                },
            ));
        }
        if let Some(request) = &self.sessions {
            controls.push_str(&format!(
                " · {}: {}",
                keys.hint(KeyAction::Scope),
                if request.all_workspaces {
                    "current folder"
                } else {
                    "all folders"
                }
            ));
        }
        crate::display_text::pack_controls(&controls, width)
    }

    /// Render against the final budget, after composer and status allocation.
    pub fn rows(&mut self, width: usize, height: usize, theme: &Theme) -> PickerFrame {
        self.invalidate_visibility();
        let Some(picker) = &self.active else {
            return PickerFrame {
                rows: Vec::new(),
                paint: PickerPaint {
                    candidate: None,
                    viewport: self.viewport.prepare(0),
                },
            };
        };
        let matching = self.matching();
        let title = if let Some(editor) = &self.scope_editor {
            editor.title()
        } else if let Some(models) = &self.models {
            format!(
                "{} · {}",
                picker.title,
                if models.scoped {
                    "scoped"
                } else {
                    "all models"
                }
            )
        } else if self.named_only {
            format!("{} · named only", picker.title)
        } else {
            picker.title.to_owned()
        };
        let title = if self.loading() {
            format!("{title} · {}", self.loading_label())
        } else {
            format!("{title} · {} match(es)", matching.len())
        };
        let mut rows = vec![Line::styled(
            crate::display_text::fit_line(&title, width),
            theme.style(Role::Heading),
        )];
        if let Some(notice) = &self.notice {
            let mut wrapped = Vec::new();
            push_wrapped(&mut wrapped, notice, width);
            rows.extend(
                wrapped
                    .into_iter()
                    .map(|row| Line::styled(row, theme.style(Role::Secondary))),
            );
        }
        // At small sizes the selected result outranks metadata and notices:
        // Confirmation must not select a row clipped away by another row.
        let selected_row = usize::from(!matching.is_empty());
        rows.truncate(height.saturating_sub(selected_row));
        if picker.is_theme() {
            use ratatui::text::Span;
            let mut sample = Vec::new();
            for roles in [
                &[
                    ("Heading", Role::Heading),
                    ("warning", Role::Warning),
                    ("error", Role::Error),
                ][..],
                &[
                    ("Code", Role::Code),
                    ("keyword", Role::SyntaxKeyword),
                    ("string", Role::SyntaxString),
                ],
                &[
                    ("Added", Role::Added),
                    ("removed", Role::Removed),
                    ("link", Role::Link),
                ],
            ] {
                let mut spans = Vec::new();
                for (index, (label, role)) in roles.iter().enumerate() {
                    if index > 0 {
                        spans.push(Span::raw(" · "));
                    }
                    spans.push(Span::styled(*label, theme.style(*role)));
                }
                crate::display_text::push_styled(&mut sample, "", "", Line::from(spans), width);
            }
            let available = height.saturating_sub(rows.len() + selected_row);
            rows.extend(sample.into_iter().take(available));
        }
        let mut separate_model_badge = false;
        if let Some((detail, is_model)) = matching.get(picker.selected).and_then(|index| {
            let item = &picker.items[*index];
            if matches!(item.value, PickerValue::Model { .. }) {
                models::selected_detail(item, width.saturating_sub(2)).map(|detail| (detail, true))
            } else {
                item.detail.as_deref().map(|detail| (detail, false))
            }
        }) {
            let available = height.saturating_sub(rows.len() + selected_row);
            if available > 0 {
                let mut detail_rows = Vec::new();
                push_wrapped(&mut detail_rows, detail, width);
                detail_rows.truncate(available);
                separate_model_badge = is_model && !detail_rows.is_empty();
                rows.extend(
                    detail_rows
                        .into_iter()
                        .map(|row| Line::styled(row, theme.style(Role::Secondary))),
                );
            }
        }
        let visible = height.saturating_sub(rows.len());
        let (start, visible) = if matches!(
            picker.items.first().map(|item| &item.value),
            Some(PickerValue::Model { .. } | PickerValue::PlanModel(..))
        ) {
            // Like Pi, keep a compact model list with nearby choices on
            // both sides of the active row where the terminal permits.
            let visible = visible.min(10);
            let start = picker
                .selected
                .saturating_sub(visible / 2)
                .min(matching.len().saturating_sub(visible));
            (start, visible)
        } else {
            (
                picker.selected.saturating_sub(visible.saturating_sub(1)),
                visible,
            )
        };
        let mut selected_visible = false;
        let list_top = rows.len();
        for (index, item) in matching.iter().enumerate().skip(start).take(visible) {
            let selected = index == picker.selected;
            let marker = if selected { '›' } else { ' ' };
            let check = self
                .scope_editor
                .as_ref()
                .map_or("", |editor| if editor.enabled(*item) { "✓ " } else { "  " });
            let prefix_width = 2 + usize::from(!check.is_empty()) * 2;
            let (row, candidate_visible) = if width > prefix_width {
                let item = &picker.items[*item];
                let room = width - prefix_width;
                let (label, omitted) = if matches!(item.value, PickerValue::Model { .. })
                    && !(selected && separate_model_badge)
                {
                    models::fit_item(item, room)
                } else {
                    fit_line_with_status(&item.label, room)
                };
                // An omission marker or check mark is not candidate text.
                let visible = !label.is_empty() && !(omitted && label == "…");
                (format!("{marker} {check}{label}"), visible)
            } else {
                (marker.to_string(), false)
            };
            selected_visible |= selected && candidate_visible;
            let style = if selected {
                theme.style(Role::Selected)
            } else if matches!(
                picker.items[*item].value,
                PickerValue::Model { ready: false, .. }
            ) {
                let muted = theme.style(Role::Secondary);
                if muted == theme.style(Role::Text) {
                    // The terminal hasn't supplied colors. Faint applies only
                    // to this unavailable, unselected option, not key hints.
                    muted.add_modifier(ratatui::style::Modifier::DIM)
                } else {
                    muted
                }
            } else {
                theme.style(Role::Text)
            };
            rows.push(Line::styled(row, style));
        }
        let candidate = selected_visible.then(|| {
            self.visibility.prepare(PickerCandidate::of(
                &picker.items[matching[picker.selected]],
            ))
        });
        let paint = PickerPaint {
            candidate,
            viewport: self.viewport.prepare(rows.len() - list_top),
        };
        PickerFrame { rows, paint }
    }

    fn loading_label(&self) -> &'static str {
        if self.job.as_ref().is_some_and(|job| {
            matches!(job.request, PickerRequest::Account(..)) && job.stop.is_cancelled()
        }) {
            return "cancelling…";
        }
        match self.waiting.as_ref().or_else(|| {
            self.job
                .as_ref()
                .filter(|job| !job.stop.is_cancelled())
                .map(|job| &job.request)
        }) {
            Some(PickerRequest::Sessions(_)) => "discovering saved Sessions…",
            Some(PickerRequest::Account(_, request)) => request.progress(),
            Some(PickerRequest::Files(_)) | None => "discovering files…",
        }
    }

    pub fn loading(&self) -> bool {
        self.account_busy()
            || self.waiting.is_some()
            || self
                .job
                .as_ref()
                .is_some_and(|job| !job.stop.is_cancelled())
    }

    pub fn has_job(&self) -> bool {
        self.job.is_some()
    }

    pub fn account_busy(&self) -> bool {
        matches!(self.waiting, Some(PickerRequest::Account(..)))
            || self
                .job
                .as_ref()
                .is_some_and(|job| matches!(job.request, PickerRequest::Account(..)))
    }

    pub fn cancel_account(&mut self) {
        if matches!(self.waiting, Some(PickerRequest::Account(..))) {
            self.close();
        } else if let Some(job) = &self.job
            && matches!(job.request, PickerRequest::Account(..))
        {
            job.stop.cancel();
        }
    }

    pub fn account(
        &mut self,
        host: std::sync::Arc<ion_app::Host>,
        request: super::plan::PlanRequest,
    ) {
        self.open(Picker {
            title: request.title(),
            query: String::new(),
            selected: 0,
            items: Vec::new(),
        });
        self.waiting = Some(PickerRequest::Account(host, request));
        self.admit();
    }

    pub fn close(&mut self) {
        self.active = None;
        self.query_cursor = None;
        self.notice = None;
        self.invalidate_visibility();
        self.waiting = None;
        self.files = None;
        self.sessions = None;
        self.named_only = false;
        self.session_selection_moved = false;
        self.models = None;
        self.scope_editor = None;
        if let Some(job) = &mut self.job {
            job.stop.cancel();
            // Drop queued rows and unblock a producer waiting for room.
            // The read-only worker remains owned until it has joined.
            job.session_batches = None;
        }
    }

    pub fn open(&mut self, picker: Picker) {
        self.close();
        self.active = Some(picker);
        self.query_cursor = None;
    }

    pub fn append_item(&mut self, item: PickerItem) {
        if let Some(picker) = &mut self.active {
            picker.items.push(item);
            self.invalidate_visibility();
        }
    }

    pub fn files(&self, scope: &FileScope) -> Option<&[String]> {
        self.files
            .as_ref()
            .filter(|(root, _)| root == scope)
            .map(|(_, paths)| paths.as_slice())
    }

    pub fn request_files(&mut self, scope: &FileScope) {
        if self.files(scope).is_some()
            || matches!(&self.waiting, Some(PickerRequest::Files(request)) if request == scope)
            || self.job.as_ref().is_some_and(|job| {
                !job.stop.is_cancelled()
                    && matches!(&job.request, PickerRequest::Files(request) if request == scope)
            })
        {
            return;
        }
        self.close();
        self.waiting = Some(PickerRequest::Files(scope.clone()));
        self.admit();
    }

    pub fn cancel_files(&mut self) {
        self.files = None;
        if matches!(&self.waiting, Some(PickerRequest::Files(_))) {
            self.waiting = None;
        }
        if let Some(job) = &self.job
            && matches!(job.request, PickerRequest::Files(_))
        {
            job.stop.cancel();
        }
    }

    pub fn open_sessions(&mut self, catalog: SessionCatalog, browser: SessionBrowser) {
        self.load_sessions(
            SessionRequest {
                catalog,
                browser,
                all_workspaces: false,
            },
            String::new(),
            false,
        );
    }

    fn load_sessions(&mut self, request: SessionRequest, query: String, named_only: bool) {
        self.open(Picker {
            title: if request.all_workspaces {
                "Resume session · all folders"
            } else {
                "Resume session · current folder"
            },
            query,
            selected: 0,
            items: Vec::new(),
        });
        self.sessions = Some(request.clone());
        self.named_only = named_only;
        self.waiting = Some(PickerRequest::Sessions(request));
        self.admit();
    }

    pub fn invalidate_visibility(&mut self) {
        self.visibility.invalidate();
        self.viewport.invalidate();
    }

    pub fn observe_paint(&mut self, paint: PickerPaint) {
        self.viewport.observe(paint.viewport);
        if let Some(candidate) = paint.candidate {
            self.visibility.observe(candidate);
        } else {
            self.visibility.invalidate();
        }
    }

    fn admit(&mut self) {
        if self.job.is_some() {
            return;
        }
        let Some(request) = self.waiting.take() else {
            return;
        };
        let stop = CancellationToken::new();
        let worker_stop = stop.clone();
        let mut session_batches = None;
        let task = match &request {
            PickerRequest::Files(files) => {
                let scope = files.clone();
                tokio::task::spawn_blocking(move || discover(&scope, &worker_stop))
            }
            PickerRequest::Account(host, request) => {
                let (host, request) = (host.clone(), request.clone());
                tokio::spawn(request.run(host, worker_stop))
            }
            PickerRequest::Sessions(sessions) => {
                let (send, receive) = mpsc::channel(1);
                session_batches = Some(receive);
                let sessions = sessions.clone();
                tokio::task::spawn_blocking(move || scan_sessions(sessions, worker_stop, send))
            }
        };
        self.job = Some(PickerJob {
            request,
            stop,
            task,
            session_batches,
        });
    }

    fn add_sessions(&mut self, request: &SessionRequest, sessions: Vec<SessionBrowseEntry>) {
        let Some(picker) = &mut self.active else {
            return;
        };
        if sessions.is_empty() {
            return;
        }
        let selected = self
            .session_selection_moved
            .then(|| picker.matches(self.named_only, None))
            .and_then(|matching| matching.get(picker.selected).copied())
            .and_then(|index| match &picker.items[index].value {
                PickerValue::Session { id, path, .. } => Some((*id, path.clone())),
                _ => None,
            });
        picker.items.extend(session_items(
            sessions,
            match &request.browser {
                SessionBrowser::Launch => None,
                SessionBrowser::Active(id) => Some(id.as_str()),
            },
            request.all_workspaces,
            SystemTime::now(),
        ));
        picker
            .items
            .sort_by(|a, b| b.session_rank().cmp(&a.session_rank()));
        picker.selected = selected
            .and_then(|(selected_id, selected_path)| {
                picker
                    .matches(self.named_only, None)
                    .iter()
                    .position(|&index| {
                        matches!(&picker.items[index].value,
                        PickerValue::Session { id, path, .. }
                            if *id == selected_id && *path == selected_path)
                    })
            })
            .unwrap_or(0);
        self.invalidate_visibility();
    }

    // Await by reference: losing a select race leaves custody here. Drain
    // validated batches before the final result. Join before replacing a job.
    pub async fn complete(&mut self) -> Option<String> {
        let job = self.job.as_mut()?;
        if let Some(batches) = &mut job.session_batches {
            if let Some(sessions) = batches.recv().await {
                if !job.stop.is_cancelled()
                    && let PickerRequest::Sessions(request) = &job.request
                {
                    let request = request.clone();
                    self.add_sessions(&request, sessions);
                }
                return None;
            }
            job.session_batches = None;
        }
        let result = (&mut job.task).await;
        let job = self.job.take().expect("joined picker work is still owned");
        let publish = !job.stop.is_cancelled();
        if let PickerRequest::Account(_, request) = &job.request
            && self
                .active
                .as_ref()
                .is_some_and(|picker| picker.title == request.title())
        {
            self.close();
        }
        let notice = match result
            .context("picker worker stopped")
            .and_then(|result| result)
        {
            Err(error) => {
                if publish && let PickerRequest::Files(request) = &job.request {
                    // Remember the failed episode so drawing cannot turn a
                    // filesystem error into an automatic retry loop.
                    self.files = Some((request.clone(), Vec::new()));
                }
                Some(format!("{}: {error:#}", job.request.failure_label()))
            }
            Ok(PickerOutput::Cancelled) => None,
            Ok(PickerOutput::AccountNotice(notice)) => Some(notice),
            Ok(PickerOutput::AccountPicker(picker, notice)) => {
                if publish {
                    self.open(*picker);
                }
                notice
            }
            Ok(PickerOutput::Files { paths, limited }) if publish => {
                let PickerRequest::Files(request) = job.request else {
                    unreachable!("file output has a file request")
                };
                self.files = Some((request, paths));
                if limited {
                    Some(format!(
                        "File discovery limited to {MAX_PATHS} paths or {MAX_ENTRIES} entries; results may be incomplete"
                    ))
                } else {
                    None
                }
            }
            Ok(PickerOutput::Sessions(sessions)) if publish => {
                let PickerRequest::Sessions(request) = job.request else {
                    unreachable!("Session output has a Session request")
                };
                self.add_sessions(&request, sessions);
                let empty = self
                    .active
                    .as_ref()
                    .is_some_and(|picker| picker.items.is_empty());
                empty.then(|| {
                    if request.all_workspaces {
                        "No saved coding Sessions".into()
                    } else {
                        "No saved Sessions for this working directory".into()
                    }
                })
            }
            Ok(PickerOutput::Files { .. } | PickerOutput::Sessions(_)) => None,
        };
        self.admit();
        // A result belongs to one surface: the visible picker, or the
        // caller's status when there is no picker to present it.
        if publish && self.active.is_some() {
            self.notice = notice;
            None
        } else {
            notice
        }
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        self.close();
        if let Some(job) = &mut self.job {
            let result = (&mut job.task)
                .await
                .context("picker worker stopped during exit");
            self.job = None;
            // Cancellation is normal; actual scan failures are not.
            result??;
        }
        Ok(())
    }

    pub fn insert(&mut self, text: &str) -> bool {
        if self.active.is_none() {
            return false;
        }
        let cursor = self.query_cursor();
        let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
        self.replace_query(cursor..cursor, &text);
        true
    }

    fn replace_query(&mut self, range: std::ops::Range<usize>, text: &str) {
        if range.is_empty() && text.is_empty() {
            return;
        }
        let picker = self.active.as_mut().expect("picker owns query");
        let cursor = range.start + text.len();
        picker.query.replace_range(range, text);
        self.query_cursor = Some(editing::grapheme_boundary(&picker.query, cursor, true));
        picker.selected = 0;
        self.session_selection_moved = false;
        self.invalidate_visibility();
    }

    pub(super) fn set_scope_notice(&mut self, notice: String) {
        if self.scope_editor.is_some() {
            self.notice = Some(notice);
            self.invalidate_visibility();
        }
    }

    fn edit_model_scope(&mut self, action: crate::keybindings::KeyAction) {
        let matching = self.matching();
        let picker = self.active.as_mut().expect("scope picker is active");
        let selected = matching.get(picker.selected).copied();
        let painted = selected.filter(|&index| {
            self.visibility.painted() == Some(&PickerCandidate::of(&picker.items[index]))
        });
        let editor = self.scope_editor.as_mut().expect("scope editor is active");
        editor.edit(action, painted, &matching);
        let updated = editor.matches(picker);
        picker.selected = selected
            .and_then(|index| updated.iter().position(|&item| item == index))
            .unwrap_or_else(|| picker.selected.min(updated.len().saturating_sub(1)));
        self.notice = None;
        self.invalidate_visibility();
    }

    pub fn move_selection(&mut self, down: bool, steps: usize) {
        let matching = self.matching();
        if self.sessions.is_some() && !matching.is_empty() {
            self.session_selection_moved = true;
        }
        if let Some(picker) = &mut self.active {
            picker.selected = if down {
                picker
                    .selected
                    .saturating_add(steps)
                    .min(matching.len().saturating_sub(1))
            } else {
                picker.selected.saturating_sub(steps)
            };
        }
        self.visibility.invalidate();
    }

    pub fn key(
        &mut self,
        key: KeyEvent,
        keys: &crate::keybindings::KeyBindings,
    ) -> Option<PickerValue> {
        use crate::keybindings::{self, KeyAction, MODEL_SCOPE, PICKER, REASONING_PICKER, TEXT};
        let context = if self.scope_editor.is_some() {
            MODEL_SCOPE
        } else if self.active.as_ref().is_some_and(Picker::is_reasoning) {
            REASONING_PICKER
        } else {
            PICKER
        };
        let action = keys.action(context, key);
        if key.repeat && action.is_some_and(KeyAction::requires_fresh_press) {
            return None;
        }
        if self.scope_editor.is_some()
            && let Some(action) = action
        {
            if action == KeyAction::ScopeSave {
                if key.repeat {
                    return None;
                }
                return self
                    .scope_editor
                    .as_ref()?
                    .save()
                    .map(PickerValue::SaveModelScope);
            }
            if matches!(
                action,
                KeyAction::Confirm
                    | KeyAction::ScopeEnable
                    | KeyAction::ScopeClear
                    | KeyAction::ScopeMoveUp
                    | KeyAction::ScopeMoveDown
                    | KeyAction::ScopeProvider
                    | KeyAction::ScopeReset
            ) || (action == KeyAction::Toggle
                && (keybindings::printable(key) != Some(' ')
                    || self
                        .active
                        .as_ref()
                        .is_some_and(|picker| picker.query.is_empty())))
            {
                if !key.repeat {
                    self.edit_model_scope(action);
                }
                return None;
            }
        }
        if action == Some(KeyAction::Scope) {
            let selected = self.selected_value().and_then(|value| match value {
                PickerValue::Model { route, .. } => Some(route.clone()),
                _ => None,
            });
            if let Some(models) = &mut self.models {
                models.scoped = !models.scoped;
                let matching = self.matching();
                let picker = self.active.as_mut().expect("model picker is active");
                picker.selected = matching
                    .iter()
                    .position(|index| {
                        matches!(&picker.items[*index].value,
                        PickerValue::Model { route, .. } if Some(route) == selected.as_ref())
                    })
                    .unwrap_or(0);
                self.invalidate_visibility();
                return None;
            }
        }
        if action == Some(KeyAction::Scope)
            && let Some(mut request) = self.sessions.clone()
        {
            request.all_workspaces = !request.all_workspaces;
            let query = self
                .active
                .as_ref()
                .expect("Session browser is active")
                .query
                .clone();
            let cursor = self.query_cursor;
            self.load_sessions(request, query, self.named_only);
            self.query_cursor = cursor;
            return None;
        }
        if action == Some(KeyAction::NamedSessions) && self.sessions.is_some() {
            let picker = self.active.as_mut().expect("Session browser is active");
            let selected = picker
                .matches(self.named_only, None)
                .get(picker.selected)
                .copied();
            self.named_only = !self.named_only;
            let matching = picker.matches(self.named_only, None);
            // Keep the same Session if it survives; filtering must not silently
            // turn a selection into a different conversation.
            picker.selected = selected
                .and_then(|selected| matching.iter().position(|index| *index == selected))
                .unwrap_or(0);
            self.invalidate_visibility();
            return None;
        }
        let cursor = self.query_cursor();
        let query = &self.active.as_ref().expect("picker is active").query;
        if let Some(edit) = action
            .or_else(|| keys.action(TEXT, key))
            .and_then(|action| editing::apply(query, cursor, action))
        {
            match edit {
                Edit::Move(cursor) => self.query_cursor = Some(cursor),
                Edit::Delete { range, .. } => self.replace_query(range, ""),
            }
            return None;
        }
        let can_choose = !self.loading() || self.sessions.is_some();
        let matching = self.matching();
        let picker = self.active.as_mut().expect("picker is active");
        match action {
            Some(KeyAction::Cancel | KeyAction::Interrupt) => self.close(),
            Some(KeyAction::SelectUp | KeyAction::SelectDown) => {
                self.move_selection(action == Some(KeyAction::SelectDown), 1);
            }
            Some(KeyAction::SelectPageUp | KeyAction::SelectPageDown) => {
                if let Some(&steps) = self.viewport.painted()
                    && steps > 0
                {
                    self.move_selection(action == Some(KeyAction::SelectPageDown), steps);
                }
            }
            Some(
                KeyAction::Confirm
                | KeyAction::Toggle
                | KeyAction::ScopeSave
                | KeyAction::ReasoningSave,
            ) if can_choose
                && (matches!(action, Some(KeyAction::Confirm | KeyAction::ReasoningSave))
                    || (action == Some(KeyAction::ScopeSave) && self.save_model_default)
                    || (picker.query.is_empty()
                        && picker
                            .items
                            .iter()
                            .any(|item| matches!(item.value, PickerValue::Setting(_))))) =>
            {
                if key.repeat {
                    return None;
                }
                let index = matching.get(picker.selected).copied();
                let index = index.filter(|index| {
                    self.visibility.painted().is_some_and(|painted| {
                        *painted == PickerCandidate::of(&picker.items[*index])
                    })
                });
                if let Some(save @ (KeyAction::ScopeSave | KeyAction::ReasoningSave)) = action {
                    let value = match (save, &picker.items[index?].value) {
                        (KeyAction::ReasoningSave, PickerValue::Reasoning(reasoning)) => {
                            PickerValue::DefaultReasoning(*reasoning)
                        }
                        (KeyAction::ScopeSave, PickerValue::Model { route: model, .. }) => {
                            PickerValue::DefaultModel(model.clone())
                        }
                        (KeyAction::ScopeSave, PickerValue::PlanModel(models, slug, _)) => {
                            PickerValue::PlanModel(models.clone(), slug.clone(), true)
                        }
                        _ => return None,
                    };
                    self.close();
                    return Some(value);
                }
                if let Some(index) = index {
                    // These actions leave the picker in place. Recorded tool
                    // details take input priority until the inspector closes.
                    let retained = match picker.items[index].value {
                        PickerValue::Setting(setting) => Some(PickerValue::Setting(setting)),
                        PickerValue::Themes => Some(PickerValue::Themes),
                        PickerValue::CompletionDelivery(policy) => {
                            Some(PickerValue::CompletionDelivery(policy))
                        }
                        PickerValue::LiveTool(identity) => Some(PickerValue::LiveTool(identity)),
                        PickerValue::CommittedTool(identity) => {
                            Some(PickerValue::CommittedTool(identity))
                        }
                        _ => None,
                    };
                    if retained.is_some() {
                        self.invalidate_visibility();
                        return retained;
                    }
                }
                let value = index.map(|index| picker.items.remove(index).value);
                if value.is_some() {
                    self.close();
                }
                return value;
            }
            None | Some(KeyAction::Toggle) => {
                if let Some(ch) = keybindings::printable(key) {
                    self.replace_query(cursor..cursor, ch.encode_utf8(&mut [0; 4]));
                }
            }
            _ => {}
        }
        None
    }
}

fn scan_sessions(
    request: SessionRequest,
    stop: CancellationToken,
    send: mpsc::Sender<Vec<SessionBrowseEntry>>,
) -> Result<PickerOutput> {
    let mut batch = Vec::new();
    let mut last: Option<Instant> = None;
    let finished = request
        .catalog
        .browse(request.all_workspaces, &stop, |candidate| {
            batch.push(candidate);
            if batch.len() >= 32
                || last.is_none_or(|time| time.elapsed() >= Duration::from_millis(50))
            {
                if send.blocking_send(std::mem::take(&mut batch)).is_err() {
                    stop.cancel();
                }
                last = Some(Instant::now());
            }
        })?;
    Ok(finished.map_or(PickerOutput::Cancelled, |()| PickerOutput::Sessions(batch)))
}

pub(super) struct PickerFrame {
    pub rows: Vec<Line<'static>>,
    pub paint: PickerPaint,
}

pub(super) struct PickerPaint {
    candidate: Option<Prepared<PickerCandidate>>,
    viewport: Prepared<usize>,
}

/// The exact retained typed choice, not a filtered display ordinal or provider
/// name. The pointer is compared only, never dereferenced. Its vector stays
/// frozen until replacement/removal, which revokes the visibility episode.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct PickerCandidate(*const PickerItem);

impl PickerCandidate {
    fn of(item: &PickerItem) -> Self {
        Self(std::ptr::from_ref(item))
    }
}

#[cfg(test)]
impl Pickers {
    pub(super) fn painted_rows(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let frame = self.rows(width, height, theme);
        self.observe_paint(frame.paint);
        frame.rows
    }
}

mod models;
#[cfg(test)]
mod tests;
