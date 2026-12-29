use super::super::{Job, sessions};
use crate::{PickerRow, SessionRows, SessionTarget, TreeTarget, TuiApp, TuiError, TuiHost};
use ion_agent::SessionClient;
use std::{io, time::Duration};

type Page = (Vec<PickerRow<SessionTarget>>, Option<SessionRows>);

#[derive(Clone, Copy, PartialEq)]
enum Models {
    Arguments,
    Cached(u64),
    Refresh(u64),
}

type Catalog = (
    Result<crate::ModelCatalog, String>,
    Option<Result<(), String>>,
);

#[derive(Default)]
pub(super) struct Jobs<'a> {
    files: Job<'a, ion_harness::FileMatches>,
    models: Job<'a, Catalog, Models>,
    sessions: Job<'a, Result<Page, String>>,
    search: Job<'a, (usize, Vec<usize>), (u64, u64)>,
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
        let request = match app.models_request() {
            Some(id) if app.refresh_models() => Some(Models::Refresh(id)),
            Some(id) => Some(Models::Cached(id)),
            None if app.needs_model_arguments() => Some(Models::Arguments),
            None => None,
        };
        self.models.sync(request.as_ref(), |&request| {
            // Resolve the provider only after the cached rows have been applied.
            let refresh = matches!(request, Models::Refresh(_)).then(|| {
                let provider = app
                    .session
                    .menu
                    .as_ref()
                    .and_then(|m| m.discovery_provider());
                tokio::time::timeout(Duration::from_secs(15), host.discover_models(provider))
            });
            Some(async move {
                let result = match refresh {
                    Some(refresh) => Some(refresh.await.unwrap_or_else(|_| {
                        Err("Model refresh timed out; showing saved and cached models".into())
                    })),
                    None => None,
                };
                (host.models().await, result)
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
                .snapshot
                .settings
                .as_ref()
                .filter(|_| !all)
                .map(|s| s.cwd.clone());
            sessions::page(host, cwd, self.rest.take().map(|(_, rows)| rows))
        });
        self.search.sync(app.session_search_key().as_ref(), |_| {
            Some(app.session_search()?.run())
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
            (id, files) = self.files.wait() => {
                app.file_scan_loaded(id, files);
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
                    && let Some(menu) = &mut app.session.menu
                {
                    menu.active = Some(crate::app::commands::Choice::Session(current.id.clone()));
                }
                app.sessions_loaded(id, page, self.rest.is_some());
            }
            (key, (count, hits)) = self.search.wait() => {
                app.searched_sessions(key, count, hits);
            }
            (id, points) = self.tree.wait() => {
                app.tree_loaded(id, points);
            }
            (request, (rows, result)) = self.models.wait() => match request {
                Models::Arguments => app.model_arguments(rows),
                Models::Cached(id) | Models::Refresh(id) => app.model_rows(host, id, rows, result),
            }
        }
        Ok(())
    }
}
