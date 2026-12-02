//! The first-party ChatGPT plan route. The selected account, endpoint and
//! billing mode cannot be overridden by API-key or model configuration.

use std::path::PathBuf;

use ion_ai::ModelRef;
use ion_core::{Agent, Clock, TokioClock, ToolSet};
use serde::Deserialize;
use tokio::sync::OnceCell;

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
    endpoints: Arc<PlanEndpoints>,
}

struct PlanEndpoints {
    client: Client,
    models: Url,
    responses: Url,
}

impl PlanEndpoints {
    fn new(models: &str, responses: &str, https_only: bool) -> Result<Arc<Self>, ProviderError> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .https_only(https_only)
            .connect_timeout(DISCOVERY_TIMEOUT)
            .build()
            .map_err(|_| transport("ChatGPT plan HTTP client setup failed"))?;
        Ok(Arc::new(Self {
            client,
            models: parse_endpoint(models)?,
            responses: parse_endpoint(responses)?,
        }))
    }

    fn official() -> Result<Arc<Self>, ProviderError> {
        Self::new(MODELS, RESPONSES, true)
    }
}

impl ChatGptPlan {
    pub fn new(store: ProfileStore, profile: ProfileId) -> Result<Self, ProviderError> {
        Ok(Self::with_endpoints(
            store,
            profile,
            PlanEndpoints::official()?,
        ))
    }

    /// Whether an identity belongs to the reserved plan route family.
    pub fn is_saved_identity(model: &ModelRef) -> bool {
        model
            .provider
            .starts_with(crate::auth::chatgpt::PLAN_ROUTE_PREFIX)
    }

    fn with_endpoints(
        store: ProfileStore,
        profile: ProfileId,
        endpoints: Arc<PlanEndpoints>,
    ) -> Self {
        let provider = store.plan_provider(&profile);
        Self {
            store,
            profile,
            provider,
            endpoints,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_fixture(store: ProfileStore, profile: ProfileId, base: &str) -> Self {
        Self::with_endpoints(store, profile, fixture_endpoints(base))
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
            .endpoints
            .client
            .get(self.endpoints.models.clone())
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

    /// The opaque account-specific provider ID used in saved model identities.
    pub fn provider(&self) -> &str {
        &self.plan.provider
    }

    /// Bind exactly a listed slug to this account's plan.
    pub fn bind(&self, slug: &str) -> Result<ChatGptModel, ProviderError> {
        self.require_listed(slug)?;
        let identity = ModelRef {
            provider: self.plan.provider.clone(),
            model: slug.to_owned(),
        };
        Ok(ChatGptModel::bound(
            identity,
            &self.plan.endpoints,
            PlanAccess::Listed(self.plan.clone()),
        ))
    }

    fn require_listed(&self, slug: &str) -> Result<(), ProviderError> {
        if self.entries.iter().any(|model| model.slug == slug) {
            return Ok(());
        }
        let profile = &self.plan.profile;
        Err(invalid(&format!(
            "model {slug} is not listed for ChatGPT profile {profile}. Run `ion chatgpt models {profile}` and explicitly select a model with `--chatgpt PROFILE/MODEL`."
        )))
    }
}

/// The chosen plan model and immutable first-party transport. The route ID is
/// installation- and profile-specific without storing the account ID in Sessions.
#[derive(Clone)]
pub struct ChatGptModel {
    binding: Arc<PlanBinding>,
    service: Arc<HttpModelService>,
}

impl std::fmt::Debug for ChatGptModel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChatGptModel")
            .field("identity", self.identity())
            .finish_non_exhaustive()
    }
}

impl ChatGptModel {
    /// Bind only the saved identity. Local profile resolution and discovery
    /// wait for admission. A missing account or slug never selects a fallback.
    pub fn saved(directory: PathBuf, identity: ModelRef) -> Result<Self, ProviderError> {
        Self::saved_with_endpoints(directory, identity, PlanEndpoints::official()?)
    }

    fn saved_with_endpoints(
        directory: PathBuf,
        identity: ModelRef,
        endpoints: Arc<PlanEndpoints>,
    ) -> Result<Self, ProviderError> {
        if !ChatGptPlan::is_saved_identity(&identity) || !valid_slug(&identity.model) {
            return Err(invalid("invalid saved ChatGPT plan identity"));
        }
        Ok(Self::bound(
            identity,
            &endpoints,
            PlanAccess::Saved {
                directory,
                endpoints: endpoints.clone(),
                listed: OnceCell::new(),
            },
        ))
    }

    #[cfg(test)]
    pub(crate) fn saved_for_fixture(directory: PathBuf, identity: ModelRef, base: &str) -> Self {
        Self::saved_with_endpoints(directory, identity, fixture_endpoints(base)).unwrap()
    }

    fn bound(identity: ModelRef, endpoints: &PlanEndpoints, access: PlanAccess) -> Self {
        let binding = Arc::new(PlanBinding { identity, access });
        let service = Arc::new(HttpModelService {
            client: endpoints.client.clone(),
            endpoint: endpoints.responses.clone(),
            wire: HttpWire::OpenAiResponses,
            auth: RouteAuth::Plan(binding.clone()),
            capabilities: ModelCapabilities::conservative(),
            context_window_tokens: None,
            gateway: Default::default(),
            dispatch: None,
        });
        Self { binding, service }
    }

    pub fn identity(&self) -> &ModelRef {
        &self.binding.identity
    }

    pub fn profile(&self) -> Option<&ProfileId> {
        self.binding.listed().map(|plan| &plan.profile)
    }

    pub async fn validate_access(&self, stop: &CancellationToken) -> Result<(), ProviderError> {
        self.binding.authorization(stop).await.map(|_| ())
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
            self.identity().clone(),
            clock,
        ))
    }
}

enum PlanAccess {
    Listed(ChatGptPlan),
    Saved {
        directory: PathBuf,
        endpoints: Arc<PlanEndpoints>,
        listed: OnceCell<ChatGptPlan>,
    },
}

/// Immutable saved identity plus proof of the exact account's catalog match.
/// Failed or cancelled access never installs a replacement binding.
pub(super) struct PlanBinding {
    pub(super) identity: ModelRef,
    access: PlanAccess,
}

impl PlanBinding {
    fn listed(&self) -> Option<&ChatGptPlan> {
        match &self.access {
            PlanAccess::Listed(plan) => Some(plan),
            PlanAccess::Saved { listed, .. } => listed.get(),
        }
    }

    pub(super) async fn authorization(
        &self,
        stop: &CancellationToken,
    ) -> Result<HeaderValue, ProviderError> {
        let plan = match &self.access {
            PlanAccess::Listed(plan) => plan,
            PlanAccess::Saved {
                directory,
                endpoints,
                listed,
            } => {
                listed
                    .get_or_try_init(|| self.check_saved(directory, endpoints, stop))
                    .await?
            }
        };
        plan.authorization(stop).await
    }

    async fn check_saved(
        &self,
        directory: &std::path::Path,
        endpoints: &Arc<PlanEndpoints>,
        stop: &CancellationToken,
    ) -> Result<ChatGptPlan, ProviderError> {
        let unavailable = || {
            error(
                ProviderErrorKind::Authentication,
                &format!(
                    "saved ChatGPT plan account is not available for {}/{}. Check `ion chatgpt accounts`, or explicitly relaunch with `--chatgpt PROFILE/MODEL` or `--model PROVIDER/MODEL`. `ion inspect` works offline.",
                    self.identity.provider, self.identity.model,
                ),
            )
        };
        let store_error = |failure| match failure {
            StoreError::Cancelled => cancelled(),
            _ => error(
                ProviderErrorKind::Authentication,
                &format!(
                    "cannot read the saved ChatGPT plan account: {failure}. Check `ion chatgpt accounts`."
                ),
            ),
        };
        if !directory.try_exists().map_err(|_| unavailable())? {
            return Err(unavailable());
        }
        let store = ProfileStore::open(directory, stop)
            .await
            .map_err(store_error)?;
        let accounts = store.profiles(stop).await.map_err(store_error)?;
        let account = accounts
            .into_iter()
            .find(|profile| store.plan_provider(profile.id()) == self.identity.provider)
            .ok_or_else(unavailable)?;
        let plan = ChatGptPlan::with_endpoints(store, account.id().clone(), endpoints.clone());
        let verified = async {
            plan.models(stop)
                .await?
                .require_listed(&self.identity.model)
        };
        verified.await.map_err(|mut failure| {
            failure.message = format!(
                "saved ChatGPT plan binding {}/{}: {}",
                plan.profile, self.identity.model, failure.message
            );
            failure
        })?;
        Ok(plan)
    }

    pub(super) fn finish_failure(
        &self,
        failure: &mut ProviderError,
        authorization: Option<&HeaderValue>,
    ) {
        if let Some(plan) = self.listed() {
            plan.finish_failure(failure, authorization);
        }
    }
}

fn valid_slug(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

#[cfg(test)]
fn fixture_endpoints(base: &str) -> Arc<PlanEndpoints> {
    PlanEndpoints::new(
        &format!("{base}/v1/models"),
        &format!("{base}/v1/responses"),
        false,
    )
    .unwrap()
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
            .filter(|value| valid_slug(value))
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
