//! Owned inspection and binding completions, polled by the terminal's input pump.
use std::{collections::BTreeMap, future::Future, num::NonZeroUsize, path::PathBuf, pin::Pin};

use anyhow::{Context, Result};
use ion_app::{BindingChange, BindingFinished, BindingOperationId, BindingResult, SessionControl};
#[cfg(test)]
use ion_core::SessionView;
use ion_core::{PresentationCursor, Session, SessionPresentation, UnfinishedWork};

use super::{Editor, EditorDraft, Frontend, conversation};

const MAX_PARKED_DRAFTS: usize = 8;
type DraftSession = (uuid::Uuid, Option<PathBuf>);

#[cfg(test)]
mod tests;

type ReadFuture = Pin<Box<dyn Future<Output = Result<ReadOutput>> + Send>>;

pub(super) enum ReadOutput {
    History(Box<History>),
    Inspection {
        inspection: Box<super::evidence::Inspection>,
        from: Option<super::evidence::Position>,
        target_focus: super::interaction::InputTarget,
    },
    CaptureTool {
        id: uuid::Uuid,
        occurrence: ion_core::ToolOccurrence,
        result: Result<Option<Box<ion_core::ToolEvidence>>, ion_core::SessionError>,
    },
    Capture {
        id: uuid::Uuid,
        result: Result<ion_core::ToolCapturePage, ion_core::SessionError>,
    },
    Status(String),
    Notice(String),
    CredentialRemoved(String),
    Picker(Box<super::Picker>),
    Models {
        choices: ion_app::ModelChoices,
        current: ion_ai::ModelRef,
    },
    ModelScope(ion_app::ModelScopeChoices),
    ModelScopeSave {
        submitted: super::model_scope::ScopeSave,
        result: Result<()>,
    },
    ModelAccess {
        selection: ion_app::Selection,
        missing: bool,
        save_default: bool,
    },
    SelectModel {
        identity: ion_ai::ModelRef,
        default_store: Option<std::sync::Arc<ion_app::Host>>,
    },
    DefaultSaved {
        preference: DefaultPreference,
        result: Result<()>,
    },
    Reload(Box<Presentation>),
    SessionInfo(String),
    Context(super::navigation::ContextPickerValue),
    Fork(super::navigation::ForkPickerValue),
    Switch {
        path: PathBuf,
        id: uuid::Uuid,
    },
    Exported(PathBuf),
    OutputSaved {
        name: String,
        incomplete: bool,
    },
    RecoverySaved {
        id: u64,
        path: PathBuf,
    },
    RecoverySaveRefused {
        id: u64,
        path: PathBuf,
        error: anyhow::Error,
    },
    Copy(String),
}

pub(super) enum DefaultPreference {
    Model {
        identity: ion_ai::ModelRef,
        label: String,
    },
    Reasoning(ion_ai::Reasoning),
}

impl DefaultPreference {
    fn name(&self) -> &'static str {
        match self {
            Self::Model { .. } => "model",
            Self::Reasoning(_) => "generation effort",
        }
    }

    fn write(&self, store: &ion_app::Host) -> Result<()> {
        match self {
            Self::Model { identity, .. } => store.models().save_default_identity(identity.clone()),
            Self::Reasoning(reasoning) => store.models().save_default_reasoning(*reasoning),
        }
    }

    fn selected_only(&self) -> &'static str {
        match self {
            Self::Model { .. } => "Model selected for this Session; default not saved",
            Self::Reasoning(_) => "Generation effort selected for this Session; default not saved",
        }
    }

    fn status(&self, result: &Result<()>) -> String {
        match result {
            Ok(()) => match self {
                Self::Model { label, .. } => format!("Default model: {label}"),
                Self::Reasoning(reasoning) => format!("Default generation effort: {reasoning}"),
            },
            Err(error) => format!("{}: {error:#}", self.selected_only()),
        }
    }
}

pub(super) struct History {
    projection: conversation::Prepared,
    prompts: Vec<String>,
    label: String,
    reasoning: ion_ai::Reasoning,
    context: Option<Result<ion_core::ContextReport, ion_core::AgentError>>,
    usage_totals: ion_core::UsageTotals,
    unfinished: Option<UnfinishedWork<NonZeroUsize>>,
}

impl History {
    fn committed(snapshot: SessionPresentation) -> Self {
        Self {
            projection: conversation::Prepared::committed(
                snapshot.transcript,
                snapshot.id,
                snapshot.selection,
                snapshot.head_entry,
                snapshot.after,
                snapshot.checkpoint,
            ),
            prompts: snapshot.prompts,
            label: label(snapshot.id, snapshot.name),
            reasoning: snapshot.reasoning,
            context: None,
            usage_totals: snapshot.usage,
            unfinished: snapshot.unfinished,
        }
    }

    #[cfg(test)]
    pub(super) fn prepare(view: SessionView) -> Self {
        let projection = conversation::Prepared::new(&view);
        let usage_totals = view.usage().total();
        let prompts = view
            .entries
            .iter()
            .filter_map(|entry| match entry {
                ion_core::SessionEntry::TurnStarted {
                    input, completion, ..
                } if completion.is_empty() => Some(input),
                ion_core::SessionEntry::Steering { input, .. } => Some(input),
                _ => None,
            })
            .filter_map(|input| {
                input.content.iter().find_map(|part| match part {
                    ion_ai::Content::Text(text) => Some(text.clone()),
                    _ => None,
                })
            })
            .collect();
        let label = label(view.id, view.name);
        Self {
            projection,
            prompts,
            label,
            reasoning: view.reasoning,
            context: None,
            usage_totals,
            // Synthetic views are used to test transcript reconciliation, not
            // interruption notices from a committed Session cut.
            unfinished: None,
        }
    }
}

fn interruption_notice(
    work: UnfinishedWork<NonZeroUsize>,
    keys: &crate::keybindings::KeyBindings,
) -> String {
    match work {
        UnfinishedWork::Turn {
            turn,
            pending_tools: Some(tools),
        } => format!(
            "Turn {turn} interrupted · /tool {} · {} missing tool {}",
            tools.first,
            tools.count,
            if tools.count.get() == 1 {
                "result"
            } else {
                "results"
            },
        ),
        UnfinishedWork::Turn {
            turn,
            pending_tools: None,
        } => {
            format!("Turn {turn} interrupted · Send a message to continue")
        }
        UnfinishedWork::Shell { .. } => {
            let inspect = keys
                .bound_hint(crate::keybindings::KeyAction::InspectOutput)
                .unwrap_or_else(|| "/tool all".into());
            format!("Shell interrupted · {inspect} to inspect · outcome unknown")
        }
    }
}

fn label(id: uuid::Uuid, name: Option<String>) -> String {
    name.filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("Session {}", &id.to_string()[..8]))
}

struct Read {
    session: uuid::Uuid,
    generation: u64,
    path: Option<PathBuf>,
    future: ReadFuture,
    source: Option<EditorDraft>,
    projection_revision: Option<u64>,
    writes_files: bool,
    binding_intent: bool,
    reload_presentation: bool,
}

pub(super) struct ReadFinished {
    retired: bool,
    read: Read,
    result: Result<ReadOutput>,
}

pub(super) struct Presentation {
    pub(super) keys: crate::keybindings::KeyBindings,
    pub(super) themes: crate::themes::Themes,
    pub(super) footer: super::orientation::Footer,
}

pub(super) struct Binding {
    operation: BindingOperationId,
    origin: super::recovery::Origin,
    pub(super) source: Option<EditorDraft>,
    restore: Option<ion_ai::Message>,
    presentation: Option<Box<Presentation>>,
    default_store: Option<std::sync::Arc<ion_app::Host>>,
}

pub(super) enum UiEffect {
    Copy(String),
    ModelAccess {
        selection: ion_app::Selection,
        missing: bool,
        save_default: bool,
        source: Option<EditorDraft>,
    },
}

#[derive(Default)]
pub(super) struct SessionIo {
    generation: u64,
    read: Option<Read>,
    refresh_pending: bool,
    // A failed refresh is not evidence that a committed context was rolled back.
    retired_refresh: Option<Read>,
    pub(super) blocked: bool,
    pub(super) refresh_error: Option<String>,
    pub(super) binding: Option<Binding>,
    restore: Option<ion_ai::Message>,
    parked_editors: BTreeMap<DraftSession, Editor>,
}

impl SessionIo {
    pub(super) fn has_read(&self) -> bool {
        self.read.is_some() || self.retired_refresh.is_some()
    }

    pub(super) fn command_slot_occupied(&self) -> bool {
        self.binding.is_some() || (self.read.is_some() && !self.passive_refresh_in_read_slot())
    }

    fn passive_refresh_in_read_slot(&self) -> bool {
        !self.blocks_input()
            && self
                .read
                .as_ref()
                .is_some_and(|read| read.projection_revision.is_some())
    }

    pub(super) fn has_command_read(&self) -> bool {
        self.read
            .as_ref()
            .is_some_and(|read| read.projection_revision.is_none())
    }

    pub(super) fn reports_work(&self) -> bool {
        // A required refresh delays input. A routine refresh after settlement
        // must not put the terminal tab back into its working state.
        if self.blocked {
            self.read.is_some() || self.refresh_pending
        } else {
            self.has_command_read()
        }
    }

    pub(super) fn reloading_presentation(&self) -> bool {
        self.read
            .as_ref()
            .is_some_and(|read| read.reload_presentation)
            || self
                .binding
                .as_ref()
                .is_some_and(|binding| binding.presentation.is_some())
    }

    pub(super) fn has_pending_effect(&self) -> bool {
        self.binding.is_some()
            || self
                .read
                .as_ref()
                .is_some_and(|read| read.binding_intent || read.writes_files)
    }

    pub(super) fn blocks_input(&self) -> bool {
        self.blocked || self.has_pending_effect()
    }

    pub(super) fn request_refresh(&mut self) {
        self.blocked = true;
        self.schedule_refresh();
    }

    /// Refresh the view without revoking input admission for a settled Turn
    /// whose committed transcript is already present.
    pub(super) fn schedule_refresh(&mut self) {
        self.refresh_pending = true;
    }

    pub(super) fn refreshing(&self) -> bool {
        self.refresh_pending
            || self
                .read
                .as_ref()
                .is_some_and(|read| read.projection_revision.is_some())
    }

    pub(super) fn start_refresh(
        &mut self,
        control: &SessionControl<EditorDraft>,
        conversation: &conversation::Conversation,
        show_context: bool,
    ) -> Result<()> {
        if !self.refresh_pending
            || self.has_read()
            || self.binding.is_some()
            || (!self.blocked && control.is_busy())
        {
            return Ok(());
        }
        self.refresh_pending = false;
        let session = control.session();
        let io = session.io()?;
        let planning =
            show_context.then(|| (control.agent().clone(), control.instructions().to_owned()));
        let after = conversation.checkpoint(session);
        self.start(session, async move {
            Ok(ReadOutput::History(
                io.run(move |session| {
                    let snapshot = session.presentation(after)?;
                    let revision = snapshot.revision;
                    let mut history = History::committed(snapshot);
                    if let Some((agent, instructions)) = planning {
                        let context = agent.context_report(session, &instructions);
                        // A concurrent append can separate these read-only cuts.
                        // Don't attach another revision's estimate to the history.
                        if !context
                            .as_ref()
                            .is_ok_and(|report| report.revision != revision)
                        {
                            history.context = Some(context);
                        }
                    }
                    Ok(Box::new(history))
                })
                .await?,
            ))
        })?;
        self.read
            .as_mut()
            .expect("started refresh")
            .projection_revision = Some(conversation.revision());
        Ok(())
    }

    pub(super) fn start(
        &mut self,
        session: &Session,
        future: impl Future<Output = Result<ReadOutput>> + Send + 'static,
    ) -> Result<()> {
        if self.passive_refresh_in_read_slot() {
            assert!(
                self.retired_refresh.is_none(),
                "only one routine refresh can be in flight"
            );
            self.retired_refresh = self.read.take();
            self.schedule_refresh();
        }
        anyhow::ensure!(
            self.read.is_none() && self.binding.is_none(),
            "Wait for Session inspection or binding to finish"
        );
        self.read = Some(Read {
            session: session.id(),
            generation: self.generation,
            path: session.file_path().ok().map(std::path::Path::to_owned),
            future: Box::pin(future),
            source: None,
            projection_revision: None,
            writes_files: false,
            binding_intent: false,
            reload_presentation: false,
        });
        Ok(())
    }

    pub(super) fn start_binding_read(
        &mut self,
        session: &Session,
        future: impl Future<Output = Result<ReadOutput>> + Send + 'static,
    ) -> Result<()> {
        self.start(session, future)?;
        self.read
            .as_mut()
            .expect("started binding inspection")
            .binding_intent = true;
        Ok(())
    }

    pub(super) fn start_presentation_reload(
        &mut self,
        session: &Session,
        future: impl Future<Output = Result<ReadOutput>> + Send + 'static,
    ) -> Result<()> {
        self.start_binding_read(session, future)?;
        self.read
            .as_mut()
            .expect("started presentation reload")
            .reload_presentation = true;
        Ok(())
    }

    pub(super) fn start_file_write(
        &mut self,
        session: &Session,
        future: impl Future<Output = Result<ReadOutput>> + Send + 'static,
    ) -> Result<()> {
        self.start(session, future)?;
        self.read
            .as_mut()
            .expect("started native file operation")
            .writes_files = true;
        Ok(())
    }

    pub(super) fn retain_source(&mut self, source: Option<EditorDraft>) {
        if let Some(binding) = &mut self.binding {
            binding.source = source;
        } else if let Some(read) = &mut self.read {
            read.source = source;
        }
    }

    /// Drive the initial read during terminal acquisition without applying it.
    /// If acquisition wins the race, `complete` continues the same future.
    pub(super) async fn prefetch_refresh(&mut self) {
        let read = self.read.as_mut().expect("scheduled startup refresh");
        let result = read.future.as_mut().await;
        read.future = Box::pin(std::future::ready(result));
    }

    pub(super) async fn complete(&mut self) -> ReadFinished {
        let retired = self.read.is_none();
        let slot = if retired {
            &mut self.retired_refresh
        } else {
            &mut self.read
        };
        let result = slot
            .as_mut()
            .expect("guarded Session inspection")
            .future
            .as_mut()
            .await;
        ReadFinished {
            read: slot.take().expect("completed Session inspection"),
            result,
            retired,
        }
    }
}

pub(super) fn start_binding(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    change: BindingChange,
    restore: Option<ion_ai::Message>,
) -> Result<()> {
    anyhow::ensure!(
        ui.session_io.binding.is_none(),
        "Wait for the binding operation"
    );
    let origin = super::recovery::Origin::capture(runtime.session());
    if let BindingChange::SwitchSession { path, expected_id } = &change
        && ui.session_io.parked_editors.len() >= MAX_PARKED_DRAFTS
    {
        let existing = expected_id.is_some_and(|id| {
            ui.session_io
                .parked_editors
                .contains_key(&(id, Some(path.clone())))
                || id == origin.session && origin.path.as_ref() == Some(path)
        });
        anyhow::ensure!(
            existing,
            "Too many parked drafts; resume a Session with a parked draft and finish it first"
        );
    }
    let operation = runtime.start_binding(change)?;
    // Invalidate in-flight reads even for same-Session context/model changes.
    ui.session_io.generation += 1;
    ui.session_io.blocked = true;
    ui.session_io.binding = Some(Binding {
        operation,
        origin,
        source: None,
        restore,
        presentation: None,
        default_store: None,
    });
    ui.status = "Preparing Session change…".into();
    Ok(())
}

pub(super) fn start_preference_binding(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    change: BindingChange,
    default_store: Option<std::sync::Arc<ion_app::Host>>,
) -> Result<()> {
    start_binding(runtime, ui, change, None)?;
    ui.session_io
        .binding
        .as_mut()
        .expect("started preference selection")
        .default_store = default_store;
    Ok(())
}

fn save_selected_default(
    ui: &mut Frontend,
    session: &std::sync::Arc<Session>,
    store: std::sync::Arc<ion_app::Host>,
    preference: DefaultPreference,
) -> String {
    // The Session commit is already durable. Own and join the separate
    // settings write even if the terminal closes now.
    let name = preference.name();
    let selected_only = preference.selected_only();
    let write = ui.session_io.start_file_write(session, async move {
        let (preference, result) = tokio::task::spawn_blocking(move || {
            let result = preference.write(&store);
            (preference, result)
        })
        .await
        .context(selected_only)?;
        Ok(ReadOutput::DefaultSaved { preference, result })
    });
    match write {
        Ok(()) => format!("Saving default {name}…"),
        Err(error) => format!("{selected_only}: {error:#}"),
    }
}

pub(super) fn binding_finished(
    ui: &mut Frontend,
    control: &SessionControl<EditorDraft>,
    finished: BindingFinished,
) -> Result<()> {
    let pending = ui.session_io.binding.take();
    if let Some(pending) = &pending {
        anyhow::ensure!(
            pending.operation == finished.operation,
            "binding completion identity differs"
        );
    }
    // Filesystem commands and completion follow the actual binding even when
    // its canonical history is unreadable. A display snapshot never owns cwd.
    ui.cwd = control
        .session()
        .cwd()
        .context("terminal coding requires a working directory")?
        .to_owned();
    ui.model_billing = control.model_billing().cloned();
    ui.session_io.generation += 1;
    ui.session_io.request_refresh();
    match finished.result {
        Ok(result) => {
            if matches!(&result, BindingResult::SessionSwitched { .. }) {
                ui.provider_usage = super::provider_usage::UsageStatus::new(true);
            }
            let mut default_store = None;
            if let Some(pending) = pending {
                if matches!(&result, BindingResult::SessionSwitched { .. }) {
                    ui.exchange_session_editor(&pending.origin, control.session());
                }
                default_store = pending.default_store;
                ui.session_io.restore = pending.restore;
                if let Some(presentation) = pending.presentation {
                    ui.editor.break_edit_focus();
                    ui.keys = presentation.keys;
                    ui.footer = presentation.footer;
                    ui.install_reloaded_theme(presentation.themes);
                    ui.print(super::resource_commands::reloaded(
                        control.resources(),
                        control.commands(),
                        &ui.cwd,
                    ));
                }
            }
            ui.status = match result {
                BindingResult::ResourcesReloaded => String::new(),
                BindingResult::ModelSelected { adjusted_reasoning } => {
                    if let Some(reasoning) = adjusted_reasoning {
                        ui.note(format!(
                            "Generation effort adjusted to {reasoning} for this model"
                        ));
                    }
                    let model = control.agent().model();
                    if let Some(store) = default_store {
                        let identity = model.clone();
                        let label = match ui.model_billing.as_ref() {
                            Some(ion_app::ModelBilling::ChatGptPlan(Some(profile))) => {
                                format!("{} · ChatGPT plan ({profile})", model.model)
                            }
                            _ => format!("{}/{}", model.provider, model.model),
                        };
                        save_selected_default(
                            ui,
                            control.session(),
                            store,
                            DefaultPreference::Model { identity, label },
                        )
                    } else {
                        format!("Selected {}/{}", model.provider, model.model)
                    }
                }
                BindingResult::ReasoningSelected { reasoning } => match default_store {
                    Some(store) => save_selected_default(
                        ui,
                        control.session(),
                        store,
                        DefaultPreference::Reasoning(reasoning),
                    ),
                    None => "Generation effort selected".into(),
                },
                BindingResult::SessionNamed { .. } => "Session renamed".into(),
                BindingResult::SessionCreated {
                    unavailable_default,
                } => match unavailable_default {
                    Some(model) => format!(
                        "Started a new session with the current model; default {}/{} is unavailable",
                        model.provider, model.model
                    ),
                    None => "Started a new session".into(),
                },
                BindingResult::SessionCloned { session_id } => {
                    format!("Cloned conversation as {session_id}; workspace files unchanged")
                }
                BindingResult::SessionForked { session_id } => {
                    format!("Forked as {session_id}; workspace files unchanged")
                }
                BindingResult::ContextNavigated(_) => {
                    "Context selected; alternatives retained; workspace files unchanged".into()
                }
                BindingResult::SessionSwitched { diagnostics } => {
                    for diagnostic in diagnostics {
                        ui.note(format!("[mcp: {diagnostic}]"));
                    }
                    "Session resumed".into()
                }
            };
        }
        Err(error) => {
            if let Some(pending) = pending
                && let Some(source) = pending.source
            {
                let id = ui.recovery.command(
                    source,
                    pending.origin,
                    format!("Session change failed: {error:#}"),
                );
                ui.note(format!(
                    "Session change outcome requires inspection · /recovery {id} · not replayed"
                ));
            }
            ui.status =
                format!("Session change failed: {error:#}; refreshing before further input");
        }
    }
    Ok(())
}

pub(super) fn apply(
    runtime: &mut SessionControl<EditorDraft>,
    ui: &mut Frontend,
    finished: ReadFinished,
) -> Result<Option<UiEffect>> {
    let ReadFinished {
        read,
        result,
        retired,
    } = finished;
    if retired {
        return Ok(None);
    }
    if read.session != runtime.session().id() || read.generation != ui.session_io.generation {
        // A read owns its original coordinates, never a lookup of the new binding.
        if let Some(source) = read.source {
            let cause = match &result {
                Ok(ReadOutput::RecoverySaveRefused { id, path, error }) => format!(
                    "Recovery backup {id} was refused before file creation at {} after its original Session scope changed: {error:#}",
                    path.display()
                ),
                Ok(_) => {
                    "Inspection/write completed after its original Session scope changed".into()
                }
                Err(error) => format!(
                    "Inspection/write failed after its original Session scope changed: {error:#}"
                ),
            };
            let id = ui.recovery.command(
                source,
                super::recovery::Origin {
                    session: read.session,
                    path: read.path,
                },
                cause,
            );
            ui.note(format!("Late Session operation retained · /recovery {id}"));
        }
        return Ok(None);
    }
    let source = read.source;
    match result {
        Ok(ReadOutput::History(history)) => {
            if read.projection_revision != Some(ui.conversation.revision())
                || (!ui.session_io.blocked && runtime.is_busy())
            {
                // A newer observation can supersede the read's cut. Also avoid
                // installing a background snapshot ahead of the next Turn's events.
                ui.session_io.schedule_refresh();
                return Ok(None);
            }
            let unfinished = history.unfinished;
            ui.apply_history(read.path.as_deref(), *history);
            if let Some(work) = unfinished
                && !runtime.is_busy()
            {
                ui.status = interruption_notice(work, &ui.keys);
            }
            if !ui.session_io.refresh_pending {
                ui.session_io.blocked = false;
                ui.session_io.refresh_error = None;
                if let Some(input) = ui.session_io.restore.take()
                    && let Err(error) = ui.restore_input(input)
                {
                    ui.status =
                        format!("Context selected; {error}; draft retained; files unchanged");
                }
            }
        }
        Ok(ReadOutput::Inspection {
            inspection,
            from,
            target_focus,
        }) => {
            if ui.input_target() == target_focus
                && (from.is_none()
                    || from
                        == ui
                            .details
                            .as_ref()
                            .filter(|view| view.capture.is_none())
                            .and_then(super::evidence::Inspection::position))
            {
                ui.details = Some(*inspection);
            }
        }
        Ok(ReadOutput::CaptureTool {
            id,
            occurrence,
            result,
        }) => super::evidence::finish_browse(ui, runtime.session(), id, occurrence, result),
        Ok(ReadOutput::Capture { id, result }) => super::retained_output::finish(ui, id, result),
        Ok(ReadOutput::Status(status)) => ui.status = status,
        Ok(ReadOutput::Notice(notice)) => ui.print(notice),
        Ok(ReadOutput::CredentialRemoved(provider)) => {
            ui.provider_usage.credential_changed(&provider);
            ui.print(format!("Removed saved {provider} credential"));
        }
        Ok(ReadOutput::Picker(picker)) => ui.pickers.open(*picker),
        Ok(ReadOutput::Models { choices, current }) => {
            ui.pickers
                .apply_models(choices, Some(&current), "Choose model");
            ui.pickers.offer_plan_models(current);
        }
        Ok(ReadOutput::ModelScope(choices)) => ui.pickers.open_model_scope(choices),
        Ok(ReadOutput::ModelScopeSave { submitted, result }) => {
            ui.pickers.finish_model_scope_save(submitted, &result);
            ui.status = match result {
                Ok(()) => "Saved model scope".into(),
                Err(error) => format!("Model scope save failed: {error:#}"),
            };
        }
        Ok(ReadOutput::ModelAccess {
            selection,
            missing,
            save_default,
        }) => {
            return Ok(Some(UiEffect::ModelAccess {
                selection,
                missing,
                save_default,
                source,
            }));
        }
        Ok(ReadOutput::SelectModel {
            identity,
            default_store,
        }) => {
            let result = start_preference_binding(
                runtime,
                ui,
                BindingChange::SelectModel(identity),
                default_store,
            );
            finish_command(ui, source, result);
        }
        Ok(ReadOutput::DefaultSaved { preference, result }) => {
            ui.status = preference.status(&result);
        }
        Ok(ReadOutput::Reload(presentation)) => {
            match start_binding(runtime, ui, BindingChange::ReloadResources, None) {
                Ok(()) => {
                    let binding = ui.session_io.binding.as_mut().expect("started reload");
                    binding.presentation = Some(presentation);
                    binding.source = source;
                }
                Err(error) => finish_command(ui, source, Err(error)),
            }
        }
        Ok(ReadOutput::SessionInfo(info)) => {
            ui.print(info);
            // /session is also the explicit refresh retry after an inspection fault.
            if ui.session_io.blocked {
                ui.session_io.request_refresh();
            }
        }
        Ok(ReadOutput::Context(value)) => {
            let result = super::navigation::apply_context(runtime, ui, value);
            finish_command(ui, source, result);
        }
        Ok(ReadOutput::Fork(value)) => {
            let result = super::navigation::apply_fork(runtime, ui, value);
            finish_command(ui, source, result);
        }
        Ok(ReadOutput::Switch { path, id }) => {
            let result = start_binding(
                runtime,
                ui,
                BindingChange::SwitchSession {
                    path,
                    expected_id: Some(id),
                },
                None,
            );
            finish_command(ui, source, result);
        }
        Ok(ReadOutput::Exported(path)) => {
            ui.status = format!("Transcript saved to {}", path.display())
        }
        Ok(ReadOutput::OutputSaved { name, incomplete }) => {
            let note = if incomplete {
                " (incomplete capture)"
            } else {
                ""
            };
            ui.status = format!("Output saved to {name}{note}");
        }
        Ok(ReadOutput::RecoverySaved { id, path }) => {
            ui.status = format!(
                "Recovery {id} inspection backup saved to {}; not replay/import authority",
                path.display()
            );
        }
        Ok(ReadOutput::RecoverySaveRefused { id, path, error }) => {
            if let Some(source) = source {
                ui.return_command_source(source);
            }
            ui.status = format!(
                "Recovery backup was not saved for {id} at {}: {error:#}",
                path.display()
            );
        }
        Ok(ReadOutput::Copy(text)) => return Ok(Some(UiEffect::Copy(text))),
        Err(error) => {
            if let Some(source) = source {
                if read.writes_files {
                    let id = ui.recovery.command(
                        source,
                        super::recovery::Origin {
                            session: read.session,
                            path: read.path,
                        },
                        format!("File operation failed: {error:#}"),
                    );
                    ui.note(format!(
                        "File operation failed; original retained · /recovery {id} · not replayed"
                    ));
                } else {
                    ui.return_command_source(source);
                }
            }
            if read.writes_files {
                ui.status =
                    format!("File operation failed: {error:#}; inspect /recovery before retrying");
            } else if read.projection_revision.is_some() {
                // A failed history read is not a harmless stale estimate.
                ui.session_io.blocked = true;
                ui.session_io.refresh_error = Some(format!("{error:#}"));
            } else {
                ui.status = format!("Session inspection failed: {error:#}");
            }
        }
    }
    Ok(None)
}

fn finish_command(ui: &mut Frontend, source: Option<EditorDraft>, result: Result<()>) {
    match result {
        Ok(()) => ui.session_io.retain_source(source),
        Err(error) => {
            if let Some(source) = source {
                ui.return_command_source(source);
            }
            ui.status = format!("Session command was not started: {error:#}");
        }
    }
}

pub(super) fn cleanup(ui: &mut Frontend, finished: ReadFinished, outcome: &mut Result<()>) {
    let ReadFinished {
        read,
        result,
        retired,
    } = finished;
    if retired {
        return;
    }
    let result = match result {
        Ok(ReadOutput::RecoverySaveRefused { id, path, error }) => {
            if let Some(source) = read.source {
                ui.return_command_source(source);
            }
            super::activity::combine_error(
                outcome,
                error.context(format!(
                    "Recovery backup {id} was not saved at {} during shutdown",
                    path.display()
                )),
            );
            return;
        }
        Ok(ReadOutput::DefaultSaved { preference, result }) => {
            ui.status = preference.status(&result);
            if let Err(error) = result.context(preference.selected_only()) {
                super::activity::combine_error(outcome, error);
            }
            return;
        }
        Ok(ReadOutput::ModelScopeSave { result, .. }) => {
            if let Err(error) = result.context("save model scope during shutdown") {
                super::activity::combine_error(outcome, error);
            }
            return;
        }
        result => result,
    };
    if let Some(source) = read.source {
        let cause = match &result {
            Ok(_) => "Session inspection/write joined during shutdown".into(),
            Err(error) => format!("Session inspection/write failed during shutdown: {error:#}"),
        };
        ui.recovery.command(
            source,
            super::recovery::Origin {
                session: read.session,
                path: read.path,
            },
            cause,
        );
    }
    if let Err(error) = result {
        super::activity::combine_error(outcome, error);
    }
}

pub(super) async fn final_history(
    session: &std::sync::Arc<Session>,
    after: Option<PresentationCursor>,
) -> Result<History> {
    Ok(session
        .reader()?
        .map_presentation(after, History::committed)
        .await?)
}

impl Frontend {
    fn exchange_session_editor(&mut self, origin: &super::recovery::Origin, session: &Session) {
        let from = (origin.session, origin.path.clone());
        let to = (
            session.id(),
            session.file_path().ok().map(std::path::Path::to_path_buf),
        );
        if from == to {
            return;
        }
        let next = self
            .session_io
            .parked_editors
            .remove(&to)
            .unwrap_or_default();
        let mut old = std::mem::replace(&mut self.editor, next);
        old.restore_browsed_draft();
        old.reset_edit_baseline();
        old.completion.clear();
        old.prompt_history = Default::default();
        if !old.draft.is_empty() || !old.attachments.is_empty() || !old.recovered.is_empty() {
            self.session_io.parked_editors.insert(from, old);
        }
    }

    pub(super) fn start_history_refresh(&mut self, runtime: &SessionControl<EditorDraft>) {
        if self.conversation.live().is_none()
            && let Err(error) = self.session_io.start_refresh(
                runtime,
                &self.conversation,
                self.footer.shows_context_estimate(),
            )
        {
            self.session_io.blocked = true;
            self.session_io.refresh_error = Some(format!("{error:#}"));
        }
    }

    pub(super) fn apply_history(&mut self, path: Option<&std::path::Path>, history: History) {
        let History {
            projection,
            prompts,
            label,
            reasoning,
            context,
            usage_totals,
            ..
        } = history;
        // The first native snapshot installs display facts, not a navigation.
        // Edits and pickers opened while it loaded still belong to this Session.
        let initialized = self.conversation.scope().is_some();
        let change = self.conversation.reconcile_prepared(path, projection);
        let same_session = !initialized || change != conversation::Change::Session;
        if !same_session {
            self.editor.reset_edit_baseline();
        }
        if change != conversation::Change::Unchanged {
            if initialized {
                self.editor.completion.clear();
                self.pickers.close();
                self.details = None;
                self.history_view = None;
            }
            self.view.follow_end();
        }
        if let Some(details) = &mut self.details
            && matches!(details.source, super::evidence::Source::Live)
        {
            details.view.invalidate();
        }
        self.editor.replace_prompt_history(prompts, same_session);
        self.session_label = label;
        self.reasoning_preference = Some(reasoning);
        self.context_estimate = context;
        self.usage_totals = usage_totals;
    }

    #[cfg(test)]
    pub(super) fn refresh_session(&mut self, session: &Session) -> Result<()> {
        self.load_history(session, &session.view()?);
        self.cwd = session
            .cwd()
            .context("terminal coding requires a working directory")?
            .to_owned();
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn load_history(&mut self, session: &Session, view: &SessionView) {
        self.apply_history(session.file_path().ok(), History::prepare(view.clone()));
    }
}
