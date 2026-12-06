use std::{
    future::Future,
    io::{self, Write},
    pin::Pin,
};

use ion_runtime::Session;

use super::{
    local::{resume, suspend},
    tty::Terminal,
};
use crate::{
    ShadowDiff, TuiApp, TuiError, TuiHost,
    app::commands::{Choice, MenuKind},
};

pub(super) fn menu(app: &mut TuiApp, host: &impl TuiHost, logout: bool) {
    let (kind, rows, choice, empty): (_, _, fn(String) -> Choice, _) = if logout {
        (
            MenuKind::Logout,
            host.logout_providers(),
            Choice::Logout,
            "No stored credentials in auth.json (environment variables are unchanged)",
        )
    } else {
        (
            MenuKind::Login,
            host.login_providers(),
            Choice::Login,
            "Login is unavailable",
        )
    };
    app.scheduler.immediate();
    if rows.is_empty() {
        app.status = Some(empty.into());
    } else {
        app.status = None;
        app.open_menu(kind, Choice::rows(rows, choice), None);
    }
}

pub(super) async fn login<W: Write>(
    session: &Session,
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<W>,
    login: impl Future<Output = Result<String, String>>,
    signal: Pin<&mut impl Future<Output = io::Result<()>>>,
) -> Result<bool, TuiError> {
    app.scheduler.immediate();
    let status = session.status_detail().await?;
    if status.compacting || (status.active_turn.is_some() && !status.passive) {
        app.status = Some("Wait for the current turn to finish before signing in".into());
        return Ok(false);
    }
    suspend(app, tty, out).await?;
    let result = tokio::select! {
        result = login => result,
        res = signal => return res.map(|()| true).map_err(Into::into),
    };
    resume(app, tty, out)?;
    app.status = Some(result.unwrap_or_else(|err| err));
    Ok(false)
}
