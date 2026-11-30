//! System-browser and CLI presentation for Ion's native ChatGPT profile store.
use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use ion_app::{
    ChatGptModel, ChatGptPlan, Host,
    auth::chatgpt::{
        ConnectionStatus, Disconnect, Profile, ProfileId, ProfileStore, SignIn, StoreError,
    },
};
use tokio::{
    process::Command,
    signal::unix::{SignalKind, signal},
};
use tokio_util::sync::CancellationToken;

use crate::{
    cli::{ChatGptAction, PlanSelection},
    metadata_field, print_stderr, print_stdout,
};

async fn store(host: &Host, stop: &CancellationToken) -> Result<ProfileStore> {
    Ok(ProfileStore::open(host.config_root().join("chatgpt"), stop).await?)
}

#[derive(Clone)]
pub(crate) enum AccountAction {
    SignIn(Option<ProfileId>),
    EnablePlan(ProfileId),
}

pub(crate) async fn profiles(host: &Host, stop: &CancellationToken) -> Result<Vec<Profile>> {
    if !host.config_root().join("chatgpt").try_exists()? {
        return Ok(Vec::new());
    }
    Ok(store(host, stop).await?.profiles(stop).await?)
}

async fn begin_account(
    host: &Host,
    action: &AccountAction,
    stop: &CancellationToken,
) -> Result<(ProfileStore, SignIn)> {
    if !host.config_root().join("chatgpt").try_exists()? {
        ensure!(
            matches!(action, AccountAction::SignIn(None)),
            "no ChatGPT account is saved; sign in first"
        );
        std::fs::create_dir_all(host.config_root())?;
    }
    let store = store(host, stop).await?;
    let attempt = match action {
        AccountAction::SignIn(profile) => store.begin_sign_in(profile.as_ref(), stop).await?,
        AccountAction::EnablePlan(profile) => store.begin_plan_consent(profile, stop).await?,
    };
    Ok((store, attempt))
}

pub(crate) async fn sign_in(
    host: &Host,
    action: &AccountAction,
    stop: &CancellationToken,
) -> Result<ProfileId> {
    let (_, attempt) = begin_account(host, action, stop).await?;
    authenticate(attempt, action, stop).await
}

pub(crate) async fn resolve(
    host: &Host,
    explicit: Option<PlanSelection>,
    saved: Option<&ion_ai::ModelRef>,
    stop: &CancellationToken,
) -> Result<ChatGptModel> {
    if let Some(selected) = explicit {
        ensure!(
            host.config_root().join("chatgpt").try_exists()?,
            "no ChatGPT account is saved for {}/{}. Run `ion chatgpt login` and `ion chatgpt accounts`. `ion inspect` works offline.",
            selected.profile,
            selected.slug
        );
        let resolved: Result<_> = async {
            Ok(
                ChatGptPlan::new(store(host, stop).await?, selected.profile.clone())?
                    .models(stop)
                    .await?
                    .bind(&selected.slug)?,
            )
        }
        .await;
        resolved.with_context(|| format!(
            "ChatGPT plan binding {}/{}. Check `ion chatgpt accounts` or use `ion inspect` offline",
            selected.profile, selected.slug
        ))
    } else {
        let model = saved.context("a saved ChatGPT plan model is required")?;
        let bound = restore_saved(host, model)?;
        let service = bound.service();
        tokio::select! {
            biased;
            () = stop.cancelled() => anyhow::bail!("ChatGPT account check interrupted"),
            result = service.validate_access() => result?,
        }
        Ok(bound)
    }
}

pub(crate) fn restore_saved(host: &Host, model: &ion_ai::ModelRef) -> Result<ChatGptModel> {
    Ok(ChatGptModel::saved(
        host.config_root().join("chatgpt"),
        model.clone(),
    )?)
}

pub(crate) async fn run(host: &Host, action: ChatGptAction) -> Result<()> {
    let stop = CancellationToken::new();
    let termination = crate::termination::Termination::listen(stop.clone(), None)?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let work = manage(host, action, &stop);
    tokio::pin!(work);
    let result = tokio::select! {
        biased;
        _ = interrupt.recv() => {
            stop.cancel();
            work.await
        }
        result = &mut work => result,
    };
    termination.finish(result).await
}

async fn manage(host: &Host, action: ChatGptAction, stop: &CancellationToken) -> Result<()> {
    match action {
        ChatGptAction::Accounts => {
            for profile in profiles(host, stop).await? {
                show(&profile)?;
            }
        }
        ChatGptAction::Login { profile } => {
            authenticate_cli(host, AccountAction::SignIn(profile), stop).await?;
        }
        ChatGptAction::EnablePlan { profile } => {
            authenticate_cli(host, AccountAction::EnablePlan(profile), stop).await?;
        }
        ChatGptAction::Models { profile } => {
            let choices = plan_models(host, profile.clone(), stop).await?;
            for model in choices.entries() {
                print_stdout(format_args!(
                    "{profile}/{}\t{}\tChatGPT plan ({profile})",
                    metadata_field(model.slug()),
                    metadata_field(model.display_name())
                ))?;
            }
        }
        ChatGptAction::Logout { profile } => {
            let outcome = sign_out(host, &profile, stop).await?;
            let status = sign_out_status(outcome, &profile);
            if outcome == Disconnect::RemoteUnconfirmed {
                print_stderr(format_args!("{status}"))?;
            } else {
                print_stdout(format_args!("{status}"))?;
            }
        }
    }
    Ok(())
}

async fn existing_store(host: &Host, stop: &CancellationToken) -> Result<ProfileStore> {
    ensure!(
        host.config_root().join("chatgpt").try_exists()?,
        "no ChatGPT account is saved; use `ion chatgpt login`"
    );
    store(host, stop).await
}

pub(crate) async fn plan_models(
    host: &Host,
    profile: ProfileId,
    stop: &CancellationToken,
) -> Result<ion_app::ChatGptModels> {
    Ok(
        ChatGptPlan::new(existing_store(host, stop).await?, profile)?
            .models(stop)
            .await?,
    )
}

pub(crate) async fn sign_out(
    host: &Host,
    profile: &ProfileId,
    stop: &CancellationToken,
) -> Result<Disconnect> {
    Ok(existing_store(host, stop)
        .await?
        .disconnect(profile, stop)
        .await?)
}

pub(crate) fn sign_out_status(outcome: Disconnect, profile: &ProfileId) -> String {
    match outcome {
        Disconnect::AlreadySignedOut => format!("Already signed out: {profile}"),
        Disconnect::Revoked | Disconnect::NoRenewableSession => format!("Signed out: {profile}"),
        Disconnect::RemoteUnconfirmed => format!(
            "Signed out locally: {profile}. Remote revocation was not confirmed. Check ChatGPT Settings → Usage (https://chatgpt.com/settings/usage)."
        ),
    }
}

pub(crate) fn connection_label(status: ConnectionStatus) -> &'static str {
    match status {
        ConnectionStatus::SignedOut => "signed out",
        ConnectionStatus::Connected => "plan enabled",
        ConnectionStatus::PlanDisabled => "plan disabled",
        ConnectionStatus::NeedsSignIn => "needs sign-in",
        ConnectionStatus::VerificationPending => "identity verification pending",
        ConnectionStatus::RevocationPending => "sign-out pending",
        ConnectionStatus::RemoteUnconfirmed => "signed out locally (remote unconfirmed)",
    }
}

fn show(profile: &Profile) -> Result<()> {
    print_stdout(format_args!(
        "{}\t{}\t{}",
        profile.id(),
        metadata_field(profile.email().unwrap_or("")),
        connection_label(profile.status()),
    ))
}

async fn authenticate(
    attempt: SignIn,
    action: &AccountAction,
    stop: &CancellationToken,
) -> Result<ProfileId> {
    if stop.is_cancelled() {
        return Err(StoreError::Cancelled.into());
    }
    // The URL may contain an identity hint. Suppress child diagnostics and
    // never print its command, arguments or the callback. A browser is a user
    // process: closing the attempt must not kill an existing browser session.
    let launcher = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let mut browser = Command::new(launcher)
        .arg(attempt.url().as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| anyhow::anyhow!("could not launch the system browser"))?;
    let callback = attempt.callback(stop);
    tokio::pin!(callback);
    let pending = tokio::select! {
        biased;
        result = &mut callback => result?,
        opened = browser.wait() => {
            ensure!(opened.is_ok_and(|status| status.success()), "system browser could not be opened");
            callback.await?
        }
    };
    let profile = pending.profile_id().clone();
    let command = match action {
        AccountAction::SignIn(_) => "login",
        AccountAction::EnablePlan(_) => "enable-plan",
    };
    pending.finish(stop).await.with_context(|| {
        format!("ChatGPT sign-in did not finish for {profile}; check the account before retrying (`ion chatgpt {command} {profile}`)")
    })
}

async fn authenticate_cli(
    host: &Host,
    action: AccountAction,
    stop: &CancellationToken,
) -> Result<()> {
    let (store, attempt) = begin_account(host, &action, stop).await.map_err(|error| {
        if let AccountAction::SignIn(Some(profile)) = &action
            && error.downcast_ref() == Some(&StoreError::PlanDisabled)
        {
            return error.context(format!("Use `ion chatgpt enable-plan {profile}`"));
        }
        error
    })?;
    print_stderr(format_args!(
        "Continue with ChatGPT in your system browser. Press Ctrl+C to cancel."
    ))?;
    let profile = authenticate(attempt, &action, stop).await?;
    let profile = store.profile(&profile, stop).await?;
    show(&profile)?;
    if profile.status() == ConnectionStatus::PlanDisabled {
        print_stderr(format_args!(
            "Plan usage is disabled. To enable it, run `ion chatgpt enable-plan {}`. API-key billing is configured separately.",
            profile.id()
        ))?;
    }
    Ok(())
}
