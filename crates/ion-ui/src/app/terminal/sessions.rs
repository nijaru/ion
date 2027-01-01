use std::path::PathBuf;

use crate::{PickerRow, SessionRows, SessionTarget, TuiHost, app::commands::SESSION_PAGE};

pub(super) async fn page(
    host: &impl TuiHost,
    cwd: Option<PathBuf>,
    rest: Option<SessionRows>,
) -> Result<(Vec<PickerRow<SessionTarget>>, Option<SessionRows>), String> {
    let mut rows = match rest {
        Some(rows) => rows,
        None => host.sessions(cwd).await?,
    };
    let cancel = ion_agent::CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        let page = (&mut rows)
            .take(SESSION_PAGE)
            .take_while(|_| !cancel.is_cancelled())
            .collect();
        (page, (rows.len() != 0).then_some(rows))
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TuiApp;

    #[tokio::test]
    async fn exact_page_does_not_offer_load_more() {
        let rows: SessionRows = Box::new((0..SESSION_PAGE).map(|i| PickerRow {
            id: SessionTarget {
                path: format!("/logs/{i}.db").into(),
                id: ion_session::SessionId(format!("id-{i}")),
                rev: ion_session::Seq(4),
                digest: [0; 32],
                named: false,
                workspace: None,
            },
            label: format!("session {i}"),
            available: true,
        }));
        let mut app = TuiApp::new(80, 24);
        app.start_sessions();
        let (id, _) = app.sessions_request().unwrap();
        let (rows, rest) = page(&(), None, Some(rows)).await.unwrap();
        app.sessions_loaded(id, Ok(rows), rest.is_some());
        assert_eq!(
            app.session.menu.unwrap().picker.position(),
            Some((1, SESSION_PAGE))
        );
    }
}
