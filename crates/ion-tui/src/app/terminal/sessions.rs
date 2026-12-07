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
    let cancel = ion_runtime::CancellationToken::new();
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
