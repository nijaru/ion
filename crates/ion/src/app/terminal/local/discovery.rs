use super::super::{Job, boxed, recv, sessions};
use crate::{PickerRow, SessionRows, SessionTarget, TreeTarget, TuiApp, TuiError, TuiHost};
use ion_agent::SessionClient;
use std::{io, time::Duration};

type Pending<'a, T> = Option<Job<dyn Future<Output = T> + 'a>>;
type Page = (Vec<PickerRow<SessionTarget>>, Option<SessionRows>);

#[derive(Default)]
pub(super) struct Jobs<'a> {
    files: Pending<'a, Vec<String>>,
    models: Pending<'a, Result<Result<(), String>, tokio::time::error::Elapsed>>,
    sessions: Pending<'a, Result<Page, String>>,
    rest: Option<(u64, SessionRows)>,
    tree: Pending<'a, Result<Vec<PickerRow<TreeTarget>>, String>>,
}

impl<'a> Jobs<'a> {
    pub(super) fn sync(
        &mut self,
        app: &mut TuiApp,
        host: &'a impl TuiHost,
        session: &SessionClient,
    ) {
        app.sync_arguments(host);
        let request = app.models_request();
        if self.models.as_ref().map(|(id, _)| *id) != request {
            self.models = request.and_then(|id| {
                app.load_models(id, host, None);
                app.models_request().map(|id| {
                    let provider = app.menu.as_ref().and_then(|m| {
                        crate::app::commands::models::resolve(&m.all_rows, &m.query)
                            .provider
                            .map(str::to_owned)
                    });
                    let refresh = tokio::time::timeout(
                        Duration::from_secs(15),
                        host.discover_models(provider),
                    );
                    (id, boxed(refresh))
                })
            });
        }
        let scan = app.file_scan();
        if self.files.as_ref().map(|(id, _)| *id) != scan.map(|(id, ..)| id) {
            self.files = scan.map(|(id, cwd, query)| {
                (
                    id,
                    boxed(host.discover_files(cwd.to_path_buf(), query.to_owned())),
                )
            });
        }
        if self
            .rest
            .as_ref()
            .is_some_and(|(token, _)| Some(*token) != app.sessions_scope())
        {
            self.rest = None;
        }
        let request = app.sessions_request();
        if self.sessions.as_ref().map(|(id, _)| *id) != request.map(|(id, _)| id) {
            self.sessions = request.map(|(id, all)| {
                let cwd = app
                    .session
                    .settings
                    .as_ref()
                    .filter(|_| !all)
                    .map(|s| s.cwd.clone());
                let rest = self.rest.take().map(|(_, rows)| rows);
                (id, boxed(sessions::page(host, cwd, rest)))
            });
        }
        let tree_request = app.tree_request();
        if self.tree.as_ref().map(|(id, _)| *id) != tree_request {
            self.tree = None;
            if let Some(id) = tree_request {
                match session.history_binding() {
                    Some(source) => {
                        self.tree =
                            Some((id, boxed(async move { host.tree_points(&source).await })));
                    }
                    None => {
                        app.tree_loaded(id, Err("Session tree requires a saved session".into()))
                    }
                }
            }
        }
    }

    pub(super) async fn wait(
        &mut self,
        app: &mut TuiApp,
        host: &impl TuiHost,
        picking: bool,
    ) -> Result<(), TuiError> {
        tokio::select! {
            (id, paths) = recv(&mut self.files) => {
                app.files_loaded(id, paths);
            }
            (id, rows) = recv(&mut self.sessions) => {
                let page = rows.map(|(page, rest)| {
                    self.rest = rest.map(|rows| (id, rows));
                    page
                });
                if picking && let Err(err) = &page {
                    return Err(io::Error::other(format!("Could not load sessions: {err}")).into());
                }
                app.sessions_loaded(id, page, self.rest.is_some());
            }
            (id, points) = recv(&mut self.tree) => {
                app.tree_loaded(id, points);
            }
            (id, refresh) = recv(&mut self.models) => {
                let result = refresh.unwrap_or_else(|_| Err("Model refresh timed out; showing saved and cached models".into()));
                app.load_models(id, host, Some(result));
            }
        }
        Ok(())
    }
}
