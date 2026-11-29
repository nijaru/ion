//! The first-party ChatGPT plan route. The selected account, endpoint and
//! billing mode cannot be overridden by API-key or model configuration.

use anyhow::Context;
use ion_ai::ModelRef;
use ion_core::{Agent, Clock, TokioClock, ToolSet};
use serde::Deserialize;

use super::*;
use crate::auth::chatgpt::{ProfileId, ProfileStore, StoreError};

const MODELS: &str = "https://api.openai.com/v1/models";
const RESPONSES: &str = "https://api.openai.com/v1/responses";
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CATALOG_BYTES: usize = 1024 * 1024;

/// Explicit access to the official ChatGPT plan endpoint for one saved profile.
/// Constructing a handle does not authenticate or send a request.
#[derive(Clone)]
pub struct ChatGptPlan {
    store: ProfileStore,
    profile: ProfileId,
    provider: String,
    client: Client,
    models: Url,
    responses: Url,
}

impl ChatGptPlan {
    pub fn new(store: ProfileStore, profile: ProfileId) -> Result<Self, ProviderError> {
        Self::with_urls(store, profile, MODELS, RESPONSES, true)
    }

    /// Whether an identity belongs to the reserved plan route family.
    pub fn is_saved_identity(model: &ModelRef) -> bool {
        model
            .provider
            .starts_with(crate::auth::chatgpt::PLAN_ROUTE_PREFIX)
    }

    /// Restore the original account and verify the exact slug against a fresh
    /// catalog. Never use a different registration when the saved one is gone.
    pub async fn restore(
        store: Option<ProfileStore>,
        model: &ModelRef,
        stop: &CancellationToken,
    ) -> anyhow::Result<ChatGptModel> {
        anyhow::ensure!(
            Self::is_saved_identity(model),
            "not a ChatGPT plan identity"
        );
        let unavailable = || {
            anyhow::anyhow!(
                "saved ChatGPT plan account is not available for binding {}/{}. Run `ion chatgpt accounts` to check this installation or `ion inspect` to read the Session offline. To use a different route, relaunch with `--chatgpt PROFILE/MODEL` or `--model PROVIDER/MODEL`, or start a new Session after `ion chatgpt login`.",
                model.provider,
                model.model
            )
        };
        let store = store.ok_or_else(unavailable)?;
        let accounts = store.profiles(stop).await.map_err(|error| {
            anyhow::anyhow!(
                "cannot read the saved ChatGPT binding {}/{}: {error}. Check `ion chatgpt accounts`. `ion inspect` works offline.",
                model.provider,
                model.model
            )
        })?;
        let account = accounts
            .into_iter()
            .find(|profile| store.plan_provider(profile.id()) == model.provider)
            .ok_or_else(unavailable)?;
        let plan = Self::new(store, account.id().clone())?;
        async { plan.models(stop).await?.bind_saved(model) }
            .await
            .with_context(|| {
                format!(
                    "saved ChatGPT plan binding {}/{}",
                    account.id(),
                    model.model
                )
            })
    }

    fn with_urls(
        store: ProfileStore,
        profile: ProfileId,
        models: &str,
        responses: &str,
        https_only: bool,
    ) -> Result<Self, ProviderError> {
        let provider = store.plan_provider(&profile);
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .https_only(https_only)
            .connect_timeout(DISCOVERY_TIMEOUT)
            .build()
            .map_err(|_| transport("ChatGPT plan HTTP client setup failed"))?;
        Ok(Self {
            store,
            profile,
            provider,
            client,
            models: parse_endpoint(models)?,
            responses: parse_endpoint(responses)?,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_fixture(store: ProfileStore, profile: ProfileId, base: &str) -> Self {
        Self::with_urls(
            store,
            profile,
            &format!("{base}/v1/models"),
            &format!("{base}/v1/responses"),
            false,
        )
        .unwrap()
    }

    /// Fetch this account's picker choices in provider order. Fetch again when
    /// selecting a model for a different account or refreshing stale choices.
    pub async fn models(&self, stop: &CancellationToken) -> Result<ChatGptModels, ProviderError> {
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(cancelled()),
            result = tokio::time::timeout(DISCOVERY_TIMEOUT, self.fetch_models(stop)) => {
                result.map_err(|_| error(ProviderErrorKind::Timeout, "ChatGPT model discovery timed out"))?
            }
        }
    }

    async fn fetch_models(&self, stop: &CancellationToken) -> Result<ChatGptModels, ProviderError> {
        let auth = self.authorization(stop).await?;
        let mut response = self
            .client
            .get(self.models.clone())
            .header("accept", "application/json")
            .header(AUTHORIZATION, auth.clone())
            .send()
            .await
            .map_err(|_| transport("ChatGPT model discovery request failed"))?;
        if response.status() != reqwest::StatusCode::OK {
            let mut failure = catalog_error(response).await;
            self.finish_failure(&mut failure, Some(&auth));
            return Err(failure);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| transport("ChatGPT model catalog could not be read"))?
        {
            if chunk.len() > MAX_CATALOG_BYTES - body.len() {
                return Err(invalid("ChatGPT model catalog exceeded its byte limit"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(ChatGptModels {
            plan: self.clone(),
            entries: parse_models(&body)?,
        })
    }

    pub(super) async fn authorization(
        &self,
        stop: &CancellationToken,
    ) -> Result<HeaderValue, ProviderError> {
        let access = self
            .store
            .access(&self.profile, stop)
            .await
            .map_err(|failure| self.access_failure(failure))?;
        let mut value =
            HeaderValue::from_str(&format!("Bearer {}", access.bearer())).map_err(|_| {
                let mut failure = error(
                    ProviderErrorKind::Authentication,
                    "invalid ChatGPT plan credential",
                );
                self.finish_failure(&mut failure, None);
                failure
            })?;
        value.set_sensitive(true);
        Ok(value)
    }

    fn access_failure(&self, failure: StoreError) -> ProviderError {
        use StoreError::*;
        let profile = &self.profile;
        let kind = match failure {
            Cancelled => return cancelled(),
            PlanDisabled => ProviderErrorKind::Permission,
            _ => ProviderErrorKind::Authentication,
        };
        let next = match failure {
            PlanDisabled => format!("Run `ion chatgpt enable-plan {profile}`."),
            SignedOut | SignInRequired | RefreshUnknown | Identity | InvalidClient => {
                format!("Run `ion chatgpt login {profile}` to sign in to this profile.")
            }
            SignOutPending => format!(
                "Run `ion chatgpt logout {profile}` to finish signing out, then `ion chatgpt login {profile}`."
            ),
            Missing | ProfileMismatch => String::from(
                "Check `ion chatgpt accounts`. If the original profile is unavailable, start a new Session after `ion chatgpt login`, or explicitly select a route with `--chatgpt PROFILE/MODEL` or `--model PROVIDER/MODEL`.",
            ),
            VerificationPending | RefreshNotReady | Busy => format!(
                "Retry this profile later or use `ion chatgpt logout {profile}` followed by `ion chatgpt login {profile}` to reconnect it."
            ),
            _ => String::from("Check the local profile with `ion chatgpt accounts`."),
        };
        error(
            kind,
            &format!("ChatGPT profile {profile}: {failure}. {next} `ion inspect` works offline."),
        )
    }

    pub(super) fn finish_failure(
        &self,
        failure: &mut ProviderError,
        authorization: Option<&HeaderValue>,
    ) {
        if let Some(bearer) = authorization
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
        {
            failure.message = failure.message.replace(bearer, "[redacted]");
        }
        if failure.kind == ProviderErrorKind::Authentication {
            use std::fmt::Write;
            let _ = write!(
                failure.message,
                ". To reconnect ChatGPT profile {}, run `ion chatgpt logout {}` then `ion chatgpt login {}`. `ion inspect` works offline.",
                self.profile, self.profile, self.profile,
            );
        }
    }
}

/// A model displayed in the selected account's catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanModel {
    slug: String,
    display_name: String,
}

impl PlanModel {
    pub fn slug(&self) -> &str {
        &self.slug
    }
    pub fn display_name(&self) -> &str {
        &self.display_name
    }
}

/// A catalog snapshot bound to the account that authorized discovery.
/// Current availability remains with OpenAI; a stale choice never falls back.
pub struct ChatGptModels {
    plan: ChatGptPlan,
    entries: Vec<PlanModel>,
}

impl ChatGptModels {
    pub fn entries(&self) -> &[PlanModel] {
        &self.entries
    }

    /// Bind exactly a listed slug to this account's plan.
    pub fn bind(&self, slug: &str) -> Result<ChatGptModel, ProviderError> {
        let listed = self
            .entries
            .iter()
            .find(|model| model.slug == slug)
            .ok_or_else(|| {
                let profile = &self.plan.profile;
                invalid(&format!(
                    "model {slug} is not listed for ChatGPT profile {profile}. Run `ion chatgpt models {profile}` and explicitly select a model with `--chatgpt PROFILE/MODEL`. `ion inspect` works offline."
                ))
            })?;
        let identity = ModelRef {
            provider: self.plan.provider.clone(),
            model: listed.slug.clone(),
        };
        let service = Arc::new(HttpModelService {
            client: self.plan.client.clone(),
            endpoint: self.plan.responses.clone(),
            wire: HttpWire::OpenAiResponses,
            auth: RouteAuth::Plan {
                plan: Arc::new(self.plan.clone()),
                model: identity.clone(),
            },
            capabilities: ModelCapabilities::conservative(),
            context_window_tokens: None,
        });
        Ok(ChatGptModel {
            identity,
            profile: self.plan.profile.clone(),
            service,
        })
    }

    /// Restore a saved model only when the installation, profile and slug match.
    pub fn bind_saved(&self, model: &ModelRef) -> Result<ChatGptModel, ProviderError> {
        if model.provider != self.plan.provider {
            return Err(invalid(
                "saved model does not belong to the selected ChatGPT plan account",
            ));
        }
        self.bind(&model.model)
    }
}

/// The chosen plan model and immutable first-party transport. The route ID is
/// installation- and profile-specific without storing the account ID in Sessions.
#[derive(Clone)]
pub struct ChatGptModel {
    identity: ModelRef,
    profile: ProfileId,
    service: Arc<HttpModelService>,
}

impl ChatGptModel {
    pub fn identity(&self) -> &ModelRef {
        &self.identity
    }

    pub fn profile(&self) -> &ProfileId {
        &self.profile
    }

    pub fn service(&self) -> Arc<dyn ModelService> {
        self.service.clone()
    }

    /// Bind the shared engine with caller-owned local tools and conservative
    /// planning limits. Discovery does not establish model capacities.
    pub fn agent(&self, tools: Arc<ToolSet>) -> Arc<Agent> {
        self.agent_with_clock(tools, Arc::new(TokioClock::default()))
    }

    /// Bind the shared engine using the caller's clock.
    pub fn agent_with_clock(&self, tools: Arc<ToolSet>, clock: Arc<dyn Clock>) -> Arc<Agent> {
        Arc::new(Agent::with_tool_set_and_clock(
            self.service(),
            tools,
            self.identity.clone(),
            clock,
        ))
    }
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<RawModel>,
}

#[derive(Deserialize)]
struct RawModel {
    visibility: String,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
}

fn parse_models(body: &[u8]) -> Result<Vec<PlanModel>, ProviderError> {
    let catalog: Catalog =
        serde_json::from_slice(body).map_err(|_| invalid("invalid ChatGPT model catalog"))?;
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for model in catalog
        .models
        .iter()
        .filter(|model| model.visibility == "list")
    {
        let slug = model
            .slug
            .as_deref()
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 256
                    && value.bytes().all(|byte| byte.is_ascii_graphic())
            })
            .ok_or_else(|| invalid("invalid ChatGPT model slug"))?;
        let display_name = model
            .display_name
            .as_deref()
            .filter(|value| {
                !value.trim().is_empty()
                    && value.len() <= 512
                    && !value.chars().any(char::is_control)
            })
            .ok_or_else(|| invalid("invalid ChatGPT model display name"))?;
        if !seen.insert(slug) {
            return Err(invalid("duplicate ChatGPT model slug"));
        }
        entries.push(PlanModel {
            slug: slug.to_owned(),
            display_name: display_name.to_owned(),
        });
    }
    Ok(entries)
}

fn cancelled() -> ProviderError {
    error(
        ProviderErrorKind::Cancelled,
        "ChatGPT plan access cancelled",
    )
}

async fn catalog_error(mut response: reqwest::Response) -> ProviderError {
    let status = response.status().as_u16();
    let retry_after_ms = parse_retry_after(response.headers());
    let request_id = plan_request_id(response.headers());
    let (value, body_failure) = read_http_diagnostic(&mut response).await;
    let kind = classify_status_error(status, value.as_ref());
    let detail = value
        .as_ref()
        .and_then(|value| provider_error_detail_value(value).or_else(|| problem_detail(value)));
    let mut message = format!("ChatGPT model discovery returned HTTP {status}");
    if let Some(detail) = detail {
        message.push_str(": ");
        message.push_str(&detail);
    }
    if let Some(body_failure) = body_failure {
        message.push_str(&format!("; {}", body_failure.message));
    }
    let mut failure = ProviderError {
        kind,
        message,
        retry_after_ms,
    };
    annotate_plan_failure(
        &mut failure,
        Some(status),
        value.as_ref(),
        request_id.as_deref(),
    );
    failure
}

pub(super) fn plan_request_id(headers: &HeaderMap) -> Option<String> {
    diagnostic_field(headers.get("x-request-id")?.to_str().ok()).map(str::to_owned)
}

fn diagnostic_field(value: Option<&str>) -> Option<&str> {
    value.filter(|field| {
        !field.is_empty() && field.len() <= 128 && field.bytes().all(|byte| byte.is_ascii_graphic())
    })
}

pub(super) fn annotate_plan_failure(
    failure: &mut ProviderError,
    status: Option<u16>,
    envelope: Option<&Value>,
    request_id: Option<&str>,
) {
    use ProviderErrorKind::*;
    let details = envelope.and_then(|value| value.get("error"));
    let code = diagnostic_field(details.and_then(|details| details["code"].as_str()));
    let param = diagnostic_field(details.and_then(|details| details["param"].as_str()));
    let mapped = match code {
        Some("subscription_sharing_usage_limit_exceeded") => Some((429, Quota)),
        Some(
            "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable",
        ) => Some((503, Overloaded)),
        Some("subscription_sharing_unsupported_capability") => Some((400, Unsupported)),
        Some("subscription_sharing_invalid_user") => Some((401, Authentication)),
        Some(
            "subscription_sharing_user_not_eligible"
            | "subscription_sharing_route_not_supported"
            | "chatpass_v2_scope_not_authorized"
            | "chatpass_v2_invalid_authorization_context",
        ) => Some((403, Permission)),
        _ => None,
    };
    if let Some((expected, kind)) = mapped
        && status.is_none_or(|status| expected == status)
    {
        failure.kind = kind;
        if kind == Quota {
            failure
                .message
                .push_str("; see ChatGPT Settings → Usage (https://chatgpt.com/settings/usage)");
        }
    }
    for (label, field) in [
        ("code", code),
        ("parameter", param),
        ("request ID", request_id),
    ] {
        if let Some(field) = field {
            failure.message.push_str(&format!("; {label}: {field}"));
        }
    }
}
