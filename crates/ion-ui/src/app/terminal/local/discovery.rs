use super::super::{Job, sessions};
use crate::{PickerRow, SessionRows, SessionTarget, TreeTarget, TuiApp, TuiError, TuiHost};
use ion_agent::{Notice, Observer, SessionClient};
use std::{io, time::Duration};

fn activity(tail: &ion_session::LiveTail) -> String {
    if let Some(tool) = tail.active_tools.first() {
        tool.label.clone()
    } else if tail.retry.is_some() {
        "Retrying".into()
    } else if !tail.text.is_empty() {
        "Responding".into()
    } else if !tail.reasoning.is_empty() {
        "Thinking".into()
    } else {
        "Working".into()
    }
}

async fn next_activity(mut observer: Observer) -> Option<(Observer, String)> {
    use ion_session::Entry;
    while let Some(notice) = observer.recv().await {
        let label = match notice {
            Notice::Live { tail, .. } => activity(&tail),
            Notice::Compacting(true) => "Compacting".into(),
            Notice::Lagged { .. } | Notice::Compacting(false) => "Working".into(),
            Notice::Committed(rec)
                if matches!(
                    rec.entry,
                    Entry::AssistantCommitted { .. } | Entry::ModelAborted { .. }
                ) =>
            {
                "Working".into()
            }
            _ => continue,
        };
        return Some((observer, label));
    }
    None
}

type Page = (Vec<PickerRow<SessionTarget>>, Option<SessionRows>);

#[derive(Default)]
pub(super) struct Jobs<'a> {
    agent: Job<'a, Option<(Observer, String)>, uuid::Uuid>,
    files: Job<'a, Vec<String>>,
    models: Job<'a, Result<(), String>>,
    sessions: Job<'a, Result<Page, String>>,
    rest: Option<(u64, SessionRows)>,
    tree: Job<'a, Result<Vec<PickerRow<TreeTarget>>, String>>,
}

impl<'a> Jobs<'a> {
    pub(super) fn sync(
        &mut self,
        app: &mut TuiApp,
        host: &'a impl TuiHost,
        session: &SessionClient,
    ) {
        app.sync_arguments(host);
        self.agent.sync(app.selected_agent(), |run| {
            let attach = session.delegation(*run)?.observe_with_status()?;
            Some(async move {
                let (observer, status) = attach.await.ok()?;
                Some((observer, activity(&status.live)))
            })
        });
        self.models.sync(app.models_request().as_ref(), |&id| {
            // Cached rows can satisfy a restore or close the menu on error.
            app.load_models(id, host, None);
            app.models_request()?;
            let provider = app.menu.as_ref().and_then(|m| {
                crate::app::commands::models::resolve(&m.all_rows, &m.query)
                    .provider
                    .map(str::to_owned)
            });
            let refresh =
                tokio::time::timeout(Duration::from_secs(15), host.discover_models(provider));
            Some(async move {
                refresh.await.unwrap_or_else(|_| {
                    Err("Model refresh timed out; showing saved and cached models".into())
                })
            })
        });
        let scan = app.file_scan().map(|(id, cwd, query)| (id, (cwd, query)));
        self.files.sync_with(scan, |(cwd, query)| {
            host.discover_files(cwd.to_path_buf(), query.to_owned())
        });
        if self
            .rest
            .as_ref()
            .is_some_and(|(token, _)| Some(*token) != app.sessions_scope())
        {
            self.rest = None;
        }
        self.sessions.sync_with(app.sessions_request(), |all| {
            let cwd = app
                .session
                .settings
                .as_ref()
                .filter(|_| !all)
                .map(|s| s.cwd.clone());
            sessions::page(host, cwd, self.rest.take().map(|(_, rows)| rows))
        });
        self.tree.sync(app.tree_request().as_ref(), |&id| {
            let Some(source) = session.history_binding() else {
                app.tree_loaded(id, Err("Session tree requires a saved session".into()));
                return None;
            };
            Some(async move { host.tree_points(&source).await })
        });
    }

    pub(super) async fn wait(
        &mut self,
        app: &mut TuiApp,
        host: &impl TuiHost,
        session: &SessionClient,
        picking: bool,
    ) -> Result<(), TuiError> {
        tokio::select! {
            (run,update) = self.agent.wait() => {
                if let Some((observer,label)) = update {
                    app.agent_activity(&run,&label);
                    self.agent.sync(Some(&run),|_|Some(next_activity(observer)));
                } else {
                    app.agent_activity(&run,"Closing");
                    self.agent.sync(Some(&run),|_|Some(std::future::pending()));
                }
            }
            (id, paths) = self.files.wait() => {
                app.files_loaded(id, paths);
            }
            (id, rows) = self.sessions.wait() => {
                let page = rows.map(|(page, rest)| {
                    self.rest = rest.map(|rows| (id, rows));
                    page
                });
                if picking && let Err(err) = &page {
                    return Err(io::Error::other(format!("Could not load sessions: {err}")).into());
                }
                if app.sessions_scope() == Some(id)
                    && let Ok(rows) = &page
                    && let Some(current) = rows.iter().find(|row| row.id.is_current(session))
                    && let Some(menu) = &mut app.menu
                {
                    menu.active = Some(crate::app::commands::Choice::Session(current.id.clone()));
                }
                app.sessions_loaded(id, page, self.rest.is_some());
            }
            (id, points) = self.tree.wait() => {
                app.tree_loaded(id, points);
            }
            (id, result) = self.models.wait() => {
                app.load_models(id, host, Some(result));
            }
        }
        Ok(())
    }
}
