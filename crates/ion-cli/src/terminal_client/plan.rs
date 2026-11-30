//! Account and model choices for the native ChatGPT plan route.
use std::sync::Arc;

use anyhow::{Result, ensure};
use ion_ai::ModelRef;
use ion_app::{
    Host,
    auth::chatgpt::{ConnectionStatus, Profile, ProfileId, SignInError, StoreError},
};
use tokio_util::sync::CancellationToken;

use super::picker::{Picker, PickerItem, PickerOutput, PickerValue};
use crate::chatgpt::{self, AccountAction};

#[derive(Clone)]
pub(super) enum PlanRequest {
    LoginAccounts,
    ModelAccounts(ModelRef),
    SignIn(AccountAction),
    Models(ProfileId, ModelRef),
}

impl PlanRequest {
    pub fn title(&self) -> &'static str {
        match self {
            Self::LoginAccounts | Self::ModelAccounts(_) => "ChatGPT accounts",
            Self::SignIn(_) => "Continue with ChatGPT in your browser",
            Self::Models(..) => "ChatGPT plan models",
        }
    }

    pub fn progress(&self) -> &'static str {
        match self {
            Self::LoginAccounts | Self::ModelAccounts(_) => "reading saved accounts…",
            Self::SignIn(_) => "waiting for authorization…",
            Self::Models(..) => "loading models for this account…",
        }
    }

    pub async fn run(self, host: Arc<Host>, stop: CancellationToken) -> Result<PickerOutput> {
        let result = match self {
            Self::LoginAccounts => chatgpt::profiles(&host, &stop).await.map(login_accounts),
            Self::ModelAccounts(current) => chatgpt::profiles(&host, &stop)
                .await
                .and_then(|profiles| model_accounts(profiles, current)),
            Self::SignIn(action) => {
                return match chatgpt::sign_in(&host, &action, &stop).await {
                    Ok(profile) => Ok(PickerOutput::AccountNotice(format!(
                        "ChatGPT sign-in saved for {profile}. Use /model to choose a plan model. If plan usage is disabled, enable it in /login."
                    ))),
                    Err(error) if cancelled(&error) => Ok(PickerOutput::AccountNotice(
                        "ChatGPT sign-in interrupted. Check the account in /login before retrying."
                            .into(),
                    )),
                    Err(error) => Err(error),
                };
            }
            Self::Models(profile, current) => {
                match chatgpt::plan_models(&host, profile.clone(), &stop).await {
                    Ok(models) => {
                        let models = Arc::new(models);
                        let mut items = Vec::new();
                        let mut selected = 0;
                        for entry in models.entries() {
                            let is_current = models.provider() == current.provider
                                && entry.slug() == current.model;
                            if is_current {
                                selected = items.len();
                            }
                            items.push(PickerItem {
                                label: format!(
                                    "{}{}",
                                    entry.slug(),
                                    if is_current { " (current)" } else { "" }
                                ),
                                detail: Some(format!(
                                    "{} · ChatGPT plan ({profile})",
                                    crate::metadata_field(entry.display_name())
                                )),
                                value: PickerValue::PlanModel(
                                    models.clone(),
                                    entry.slug().to_owned(),
                                ),
                            });
                        }
                        ensure!(
                            !items.is_empty(),
                            "No models listed for this ChatGPT account"
                        );
                        Ok(Picker {
                            title: "Choose ChatGPT plan model",
                            query: String::new(),
                            selected,
                            items,
                        })
                    }
                    Err(error) => Err(error),
                }
            }
        };
        if stop.is_cancelled() {
            Ok(PickerOutput::AccountNotice(
                "ChatGPT selection cancelled".into(),
            ))
        } else {
            result.map(|picker| PickerOutput::AccountPicker(Box::new(picker)))
        }
    }
}

fn cancelled(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<StoreError>(),
        Some(StoreError::Cancelled | StoreError::SignIn(SignInError::Cancelled))
    )
}

fn label(profile: &Profile) -> String {
    let id = profile.id();
    if let Some(email) = profile.email() {
        format!("{} ({id})", crate::metadata_field(email))
    } else {
        id.to_string()
    }
}

fn login_accounts(profiles: Vec<Profile>) -> Picker {
    let mut items: Vec<_> = profiles
        .into_iter()
        .filter_map(|profile| {
            let id = profile.id().clone();
            let (verb, action) = match profile.status() {
                ConnectionStatus::PlanDisabled => {
                    ("Enable plan for", AccountAction::EnablePlan(id))
                }
                ConnectionStatus::SignedOut
                | ConnectionStatus::NeedsSignIn
                | ConnectionStatus::RemoteUnconfirmed => {
                    ("Sign in as", AccountAction::SignIn(Some(id)))
                }
                _ => return None,
            };
            Some(PickerItem {
                label: format!("{verb} {}", label(&profile)),
                detail: Some(chatgpt::connection_label(profile.status()).into()),
                value: PickerValue::Plan(PlanRequest::SignIn(action)),
            })
        })
        .collect();
    items.push(PickerItem {
        label: "Sign in to ChatGPT".into(),
        detail: Some(
            "Open the system browser to connect a new account. API keys are separate.".into(),
        ),
        value: PickerValue::Plan(PlanRequest::SignIn(AccountAction::SignIn(None))),
    });
    Picker {
        title: "ChatGPT login",
        query: String::new(),
        selected: 0,
        items,
    }
}

fn model_accounts(profiles: Vec<Profile>, current: ModelRef) -> Result<Picker> {
    let items: Vec<_> = profiles
        .into_iter()
        .filter(|profile| {
            matches!(
                profile.status(),
                ConnectionStatus::Connected | ConnectionStatus::VerificationPending
            )
        })
        .map(|profile| PickerItem {
            label: format!("{} · ChatGPT plan", label(&profile)),
            detail: Some("Fetch the available models for this account".into()),
            value: PickerValue::Plan(PlanRequest::Models(profile.id().clone(), current.clone())),
        })
        .collect();
    ensure!(
        !items.is_empty(),
        "No enabled ChatGPT plan accounts. Use /login to sign in or enable plan usage."
    );
    Ok(Picker {
        title: "Choose ChatGPT account",
        query: String::new(),
        selected: 0,
        items,
    })
}
