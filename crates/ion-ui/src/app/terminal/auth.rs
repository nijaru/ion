use ion_harness::routes::is_unconfigured;
use std::io::Write;

use crate::CredentialChange;
use ion_agent::{Session, SessionClient};

use super::{
    local::{resume, suspend},
    tty::{Shutdown, Terminal},
};
use crate::{
    ShadowDiff, TuiApp, TuiError, TuiHost,
    app::commands::{Choice, MenuScreen},
};

pub(super) fn menu(app: &mut TuiApp, host: &impl TuiHost, logout: bool) {
    let (kind, rows, choice, empty): (_, _, fn(String) -> Choice, _) = if logout {
        (
            MenuScreen::Logout,
            host.logout_providers(),
            Choice::Logout,
            "No stored credentials in auth.json (environment variables are unchanged)",
        )
    } else {
        (
            MenuScreen::Login,
            host.login_providers(),
            Choice::Login,
            "Login is unavailable",
        )
    };
    app.session.scheduler.immediate();
    if rows.is_empty() {
        app.ui.status = Some(empty.into());
    } else {
        app.ui.status = None;
        app.open_menu(kind, Choice::rows(rows, choice), None);
        if !logout
            && let Some(s) = &app.session.snapshot.settings
            && !s.model_available
            && !is_unconfigured(&s.model)
            && let Some(menu) = &mut app.session.menu
        {
            menu.filter(Some(Choice::Login(s.model.provider.0.clone())));
        }
    }
}

pub(super) async fn can_prompt(
    session: &SessionClient,
    app: &mut TuiApp,
    action: &str,
) -> Result<bool, TuiError> {
    app.session.scheduler.immediate();
    let status = session.status_detail().await?;
    if status.compacting
        || app.session.manual_compact != crate::app::turns::ManualCompact::Idle
        || status.running_turn().is_some()
    {
        app.ui.status = Some(format!(
            "Wait for the current turn to finish before {action}"
        ));
        return Ok(false);
    }
    Ok(true)
}

pub(super) async fn prompt<T>(
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<impl Write>,
    signal: &mut Shutdown,
    prompt: impl Future<Output = T>,
) -> Result<T, TuiError> {
    suspend(app, tty, out).await?;
    let result = tokio::select! {
        result = prompt => result,
        res = signal.recv(false) => return Err(TuiError::Signal(res?)),
    };
    resume(app, tty, out)?;
    Ok(result)
}

pub(super) async fn login<W: Write>(
    session: &Session,
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<W>,
    host: &impl TuiHost,
    (provider, browse): (&str, bool),
    signal: &mut Shutdown,
) -> Result<(), TuiError> {
    if !can_prompt(session, app, "signing in").await? {
        return Ok(());
    }
    let result = prompt(app, tty, out, signal, host.login(provider)).await?;
    app.ui.status = Some(match result {
        Ok(msg) => {
            let show_models =
                browse
                    && app.session.snapshot.settings.as_ref().is_some_and(|s| {
                        !is_unconfigured(&s.model) && s.model.provider.0 != provider
                    });
            let msg = reload(session, host, app, provider, msg, CredentialChange::Login).await?;
            if show_models {
                app.browse_provider(provider.to_owned());
            }
            msg
        }
        Err(err) => err,
    });
    Ok(())
}

async fn reload(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    provider: &str,
    msg: String,
    change: CredentialChange,
) -> Result<String, TuiError> {
    let msg = host
        .credentials_changed(session, provider, change, msg)
        .await?;
    let settings = session.settings().await?;
    if settings.model.provider.0 == provider
        || app
            .session
            .snapshot
            .settings
            .as_ref()
            .is_none_or(|s| s.model != settings.model)
    {
        let meta = host.model_meta(&settings.model);
        super::actions::rebind_model(app, settings, meta);
    } else {
        // Preserve the live tier and metrics when only another provider changed.
        app.session.snapshot.settings = Some(settings);
    }
    Ok(msg)
}

pub(super) async fn logout(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    provider: &str,
) -> Result<(), TuiError> {
    app.session.scheduler.immediate();
    let s = session.settings().await?;
    if (s.model.provider.0 == provider
        || s.compaction_model.is_some_and(|m| m.provider.0 == provider))
        && !can_prompt(session, app, "signing out").await?
    {
        return Ok(());
    }
    app.ui.status = Some(match host.logout(provider).await {
        Ok(msg) => reload(session, host, app, provider, msg, CredentialChange::Logout).await?,
        Err(msg) => msg,
    });
    Ok(())
}
