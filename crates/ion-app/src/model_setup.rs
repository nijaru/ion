//! Host-owned model routes and defaults. Sessions store their own model and effort.

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use ion_ai::{ModelRef, Reasoning};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

mod cycling;
mod matching;
mod scope;
#[cfg(test)]
mod scope_tests;

pub use cycling::ModelCycleDirection;
pub use scope::ModelScopeEntry;

use crate::{
    HttpModelService, HttpWire,
    auth::{CredentialStatus, CredentialStore, validate_provider_id},
    catalog,
    config_file::{self, Visibility, write_json},
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Wire {
    ChatCompletions,
    #[serde(rename = "openrouter-chat")]
    OpenRouterChat,
    LlamaCppNoThinking,
    AnthropicMessages,
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    GeminiGenerateContent,
}

impl Wire {
    pub const VALUES: &[(&str, Self)] = &[
        ("chat-completions", Self::ChatCompletions),
        ("openrouter-chat", Self::OpenRouterChat),
        ("llama-cpp-no-thinking", Self::LlamaCppNoThinking),
        ("anthropic-messages", Self::AnthropicMessages),
        ("openai-responses", Self::OpenAiResponses),
        ("gemini-generate-content", Self::GeminiGenerateContent),
    ];
}

impl std::str::FromStr for Wire {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::VALUES
            .iter()
            .find_map(|(name, wire)| (*name == value).then_some(*wire))
            .ok_or_else(|| format!("unknown wire format: {value}"))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedSelection {
    pub provider: String,
    pub model: String,
    pub endpoint: Option<String>,
    pub wire: Option<Wire>,
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "crate::GatewayOptions::is_empty")]
    pub gateway: crate::GatewayOptions,
    /// Explicit custom-model capacity; absent means unknown, not a guessed window.
    pub context_window_tokens: Option<u32>,
    /// Custom-model output ceiling; absent retains the default ceiling.
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub image_input: bool,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelConfiguration {
    custom: Vec<SavedSelection>,
    default: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_reasoning: Option<Reasoning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<Vec<ModelScopeEntry>>,
}

impl ModelConfiguration {
    fn set_default(&mut self, identity: ModelRef) {
        self.default = Some(identity.clone());
        if let Some(scope) = &mut self.scope
            && !crate::ChatGptPlan::is_saved_identity(&identity)
        {
            let entry = ModelScopeEntry::Identity(identity);
            if !scope.iter().any(|saved| saved.configured() == entry) {
                scope.push(entry);
            }
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct Selection {
    pub provider: String,
    pub model: String,
    pub endpoint: String,
    pub wire: HttpWire,
    pub api_key_env: Option<String>,
    pub gateway: Option<Arc<crate::GatewayOptions>>,
    pub max_output_tokens: u32,
    pub context_window_tokens: Option<u32>,
    pub requires_key: bool,
    pub image_input: bool,
    pub capabilities: catalog::ModelCapabilities,
}

/// No explicit, restored, saved or authenticated catalog selection is available.
/// Interactive clients may offer setup; unattended callers must report the error.
#[derive(Debug)]
pub struct ModelSelectionRequired;

impl std::fmt::Display for ModelSelectionRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "no model selected; run `ion models`, then `ion use PROVIDER MODEL` or set a provider key",
        )
    }
}

impl std::error::Error for ModelSelectionRequired {}

#[derive(Debug, thiserror::Error)]
#[error("no configured route for {}/{}", .0.provider, .0.model)]
pub struct RouteNotConfigured(pub(crate) ModelRef);

impl Selection {
    /// Validate public SDK selections before a Host can associate credentials.
    pub(crate) fn validate_route_authority(&self) -> Result<crate::gateway::BoundGateway> {
        validate_configured_provider(&self.provider)?;
        if let Some(model) = catalog::find(&self.provider, &self.model) {
            ensure!(
                self.endpoint == model.endpoint
                    && self.wire == catalog_http_wire(model.wire)
                    && self.api_key_env.as_deref() == Some(model.api_key_env)
                    && self.requires_key
                    && self.gateway.is_none(),
                "catalog model must use its catalog endpoint, wire and credential source"
            );
        } else {
            validate_custom_namespace(&self.provider)?;
        }
        match &self.gateway {
            Some(gateway) => gateway.bind(&self.endpoint, self.wire),
            None => Ok(Default::default()),
        }
    }

    pub fn is_custom(&self) -> bool {
        catalog::find(&self.provider, &self.model).is_none()
    }

    pub fn identity(&self) -> ModelRef {
        ModelRef {
            provider: self.provider.clone(),
            model: self.model.clone(),
        }
    }

    pub fn credential_missing(&self, credentials: &CredentialStore) -> Result<bool> {
        Ok(self.requires_key
            && credentials.status(&self.provider, self.api_key_env.as_deref())?
                == CredentialStatus::Missing)
    }

    pub fn require_access(&self, credentials: &CredentialStore) -> Result<()> {
        if self.credential_missing(credentials)? {
            bail!("{}", self.missing_key_message());
        }
        Ok(())
    }

    pub(crate) fn missing_key_message(&self) -> String {
        let provider = &self.provider;
        let supply = self
            .api_key_env
            .as_ref()
            .map_or_else(String::new, |name| format!("set {name} or "));
        format!("no {provider} credential; {supply}run `ion login {provider}`")
    }
}

/// One locally captured catalogue and its ordered shortlist, if configured.
/// Preferences do not exclude explicit selection of other known routes.
pub struct ModelChoices {
    pub all: Vec<ModelChoice>,
    pub default: Option<ModelRef>,
    pub preferred: Option<Vec<ModelRef>>,
}

/// The saved checklist and local catalogue captured from the same document.
/// `None` follows the whole catalogue; `Some([])` selects no models.
pub struct ModelScopeChoices {
    pub all: Vec<ModelChoice>,
    pub saved: Option<Vec<ModelScopeEntry>>,
    pub invocation_override: bool,
}

pub struct ModelChoice {
    pub selected: Selection,
    pub label: &'static str,
    pub credential: CredentialStatus,
}

impl ModelChoice {
    /// Credential presence is local metadata, not remote authentication.
    pub fn is_ready(&self) -> bool {
        !self.selected.requires_key || self.credential != CredentialStatus::Missing
    }
}

pub(crate) fn validate_configured_provider(provider: &str) -> Result<()> {
    validate_provider_id(provider)?;
    ensure!(
        !provider.starts_with(crate::auth::chatgpt::PLAN_ROUTE_PREFIX),
        "ChatGPT plan models require an explicit account binding"
    );
    Ok(())
}

fn validate_custom_namespace(provider: &str) -> Result<()> {
    ensure!(
        !catalog::models()
            .iter()
            .any(|model| model.provider == provider),
        "built-in provider IDs are reserved for catalog models; use a custom provider identifier"
    );
    Ok(())
}

fn catalog_http_wire(wire: catalog::CatalogWire) -> HttpWire {
    match wire {
        catalog::CatalogWire::OpenAiResponses(_) => HttpWire::OpenAiResponses,
        catalog::CatalogWire::DeepSeekChat => HttpWire::DeepSeekChat,
        catalog::CatalogWire::MiMoChat => HttpWire::MiMoChat,
        catalog::CatalogWire::OpenRouterChat => HttpWire::OpenRouterChat,
        catalog::CatalogWire::AnthropicMessages(_) => HttpWire::AnthropicMessages,
        catalog::CatalogWire::GeminiGenerateContent(_) => HttpWire::GeminiGenerateContent,
    }
}

pub struct ModelStore {
    root: PathBuf,
    scope_override: Option<Vec<String>>,
}

impl ModelStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            scope_override: None,
        }
    }

    /// Invocation-local preferences; an empty list explicitly disables a saved scope.
    pub fn with_scope(mut self, patterns: Vec<String>) -> Self {
        self.scope_override = Some(patterns);
        self
    }

    pub fn save_default(&self, saved: &SavedSelection) -> Result<Selection> {
        validate_configured_provider(&saved.provider)?;
        // Serialize read/modify/publish, including between separate CLI processes.
        // Keep the lock inode stable while replacing the configuration document.
        let _lock = config_file::lock(&self.root.join("models.lock"), Visibility::Private)?;
        let mut configuration = self.configuration()?;
        let effective =
            if saved.endpoint.is_none() && catalog::find(&saved.provider, &saved.model).is_none() {
                ensure!(
                    saved.wire.is_none()
                        && saved.api_key_env.is_none()
                        && saved.gateway.is_empty()
                        && !saved.image_input
                        && saved.context_window_tokens.is_none()
                        && saved.max_output_tokens.is_none(),
                    "custom route overrides require --endpoint and --wire"
                );
                configuration
                    .custom
                    .iter()
                    .find(|route| route.provider == saved.provider && route.model == saved.model)
                    .context("custom model has no configured route")?
                    .clone()
            } else {
                saved.clone()
            };
        let selected = self.resolve_saved(&effective)?;
        if effective.endpoint.is_some() {
            configuration.custom.retain(|route| {
                route.provider != effective.provider || route.model != effective.model
            });
            configuration.custom.push(effective);
        }
        configuration.set_default(selected.identity());
        self.write_configuration(&configuration)?;
        Ok(selected)
    }

    /// Save an explicitly bound route without storing credentials or modifying the route.
    pub fn save_default_identity(&self, identity: ModelRef) -> Result<()> {
        let _lock = config_file::lock(&self.root.join("models.lock"), Visibility::Private)?;
        let mut configuration = self.configuration()?;
        if crate::ChatGptPlan::is_saved_identity(&identity) {
            crate::ChatGptModel::saved(self.root.join("chatgpt"), identity.clone())?;
        } else {
            validate_configured_provider(&identity.provider)?;
            self.resolve_identity_with(&identity, &configuration)?;
        }
        configuration.set_default(identity);
        self.write_configuration(&configuration)
    }

    pub fn saved_default_reasoning(&self) -> Result<Option<Reasoning>> {
        let preference = self.configuration()?.default_reasoning;
        if let Some(reasoning) = preference {
            reasoning
                .validate()
                .context("invalid default generation effort")?;
        }
        Ok(preference)
    }

    /// Save only the user's default effort, independent of the default model.
    pub fn save_default_reasoning(&self, reasoning: Reasoning) -> Result<()> {
        reasoning.validate()?;
        let _lock = config_file::lock(&self.root.join("models.lock"), Visibility::Private)?;
        let mut configuration = self.configuration()?;
        configuration.default_reasoning = Some(reasoning);
        self.write_configuration(&configuration)
            .context("save default generation effort")
    }

    /// Replace only the saved rotation, not the default, routes, or invocation override.
    pub fn save_scope(&self, entries: Option<Vec<ModelScopeEntry>>) -> Result<()> {
        for entry in entries.iter().flatten() {
            if let ModelScopeEntry::Identity(identity) = entry {
                validate_provider_id(&identity.provider)?;
                ensure!(!identity.model.is_empty(), "model ID is empty");
            }
        }
        let _lock = config_file::lock(&self.root.join("models.lock"), Visibility::Private)?;
        let mut configuration = self.configuration()?;
        configuration.scope = entries;
        self.write_configuration(&configuration)
            .context("save model scope")
    }

    fn write_configuration(&self, configuration: &ModelConfiguration) -> Result<()> {
        write_json(
            &self.root.join("models.json"),
            configuration,
            Visibility::Private,
        )
    }

    pub fn choose(
        &self,
        explicit: Option<ModelRef>,
        previous: Option<ModelRef>,
        credentials: &CredentialStore,
    ) -> Result<Selection> {
        if let Some(explicit) = explicit {
            return self.resolve_identity(&explicit);
        }
        if let Some(previous) = previous {
            return self.resolve_identity(&previous).with_context(|| {
                format!(
                    "saved session model {}/{} is unavailable; select another model explicitly",
                    previous.provider, previous.model
                )
            });
        }
        let configuration = self.configuration()?;
        ensure!(
            Self::plan_default(&configuration).is_none(),
            "the default is a ChatGPT plan model; choose an explicit API route"
        );
        self.configured_default(&configuration, credentials)
    }

    pub fn saved_default(&self) -> Result<Option<ModelRef>> {
        Ok(self.configuration()?.default)
    }

    /// Resolve the exact billing route of a new coding Session, without testing
    /// remote access. The configured rotation does not contain plan accounts.
    pub fn choose_default(&self, credentials: &CredentialStore) -> Result<crate::CodingModel> {
        let configuration = self.configuration()?;
        if let Some(identity) = Self::plan_default(&configuration) {
            return Ok(crate::CodingModel::ChatGpt(crate::ChatGptModel::saved(
                self.root.join("chatgpt"),
                identity.clone(),
            )?));
        }
        self.configured_default(&configuration, credentials)
            .map(Into::into)
    }

    fn plan_default(configuration: &ModelConfiguration) -> Option<&ModelRef> {
        configuration
            .default
            .as_ref()
            .filter(|identity| crate::ChatGptPlan::is_saved_identity(identity))
    }

    fn configured_default(
        &self,
        configuration: &ModelConfiguration,
        credentials: &CredentialStore,
    ) -> Result<Selection> {
        if let Some(entries) = self.effective_scope(configuration) {
            let choices = scope::resolve(&entries, self.choices_with(configuration, credentials)?)?;
            let mut ready = choices.into_iter().filter(ModelChoice::is_ready);
            let first = ready.next();
            let preferred = configuration
                .default
                .as_ref()
                .and_then(|default| ready.find(|choice| choice.selected.identity() == *default));
            return preferred
                .or(first)
                .map(|choice| choice.selected)
                .ok_or_else(|| ModelSelectionRequired.into());
        }
        if let Some(selected) = &configuration.default {
            return self.resolve_identity_with(selected, configuration);
        }
        for entry in catalog::models() {
            if credentials.status(entry.provider, Some(entry.api_key_env))?
                != CredentialStatus::Missing
            {
                return self.resolve_identity(&ModelRef {
                    provider: entry.provider.into(),
                    model: entry.id.into(),
                });
            }
        }
        Err(ModelSelectionRequired.into())
    }

    /// Resolve human shorthand once, before binding. Never use this to restore
    /// a stored identity or interpret a new endpoint's literal model ID.
    pub fn resolve_pattern(
        &self,
        text: &str,
        provider: Option<&str>,
        credentials: &CredentialStore,
    ) -> Result<Selection> {
        let text = text.trim();
        ensure!(!text.is_empty(), "model pattern must not be empty");
        if let Some(provider) = provider {
            validate_provider_id(&provider.to_ascii_lowercase())?;
        }
        let scoped = provider
            .map(|provider| (provider, text))
            .or_else(|| text.split_once('/'));
        if let Some(entry) = scoped.and_then(|(provider, id)| {
            catalog::models()
                .iter()
                .find(|entry| entry.provider.eq_ignore_ascii_case(provider) && entry.id == id)
        }) {
            // Preserve exact catalog lookup even if unrelated saved routes or
            // credentials are broken. Do not case-fold an exact custom ID away.
            return self.resolve_identity(&ModelRef {
                provider: entry.provider.into(),
                model: entry.id.into(),
            });
        }
        let configuration = self.configuration()?;
        let candidates = catalog::models()
            .iter()
            .map(|entry| matching::Candidate {
                provider: entry.provider,
                id: entry.id,
                name: entry.label,
            })
            .chain(
                configuration
                    .custom
                    .iter()
                    .map(|route| matching::Candidate {
                        provider: &route.provider,
                        id: &route.model,
                        name: &route.model,
                    }),
            )
            .collect::<Vec<_>>();
        let identity = |candidate: matching::Candidate<'_>| ModelRef {
            provider: candidate.provider.into(),
            model: candidate.id.into(),
        };
        let selected = matching::resolve(&candidates, text, provider, |candidate| {
            Ok(!self
                .resolve_identity_with(&identity(candidate), &configuration)?
                .credential_missing(credentials)?)
        })?;
        self.resolve_identity_with(&identity(selected), &configuration)
    }

    pub fn resolve_identity(&self, model: &ModelRef) -> Result<Selection> {
        validate_provider_id(&model.provider)?;
        let configuration = if catalog::find(&model.provider, &model.model).is_some() {
            // Explicit catalog selection is independent of saved custom routes.
            ModelConfiguration::default()
        } else {
            self.configuration()?
        };
        self.resolve_identity_with(model, &configuration)
    }

    fn resolve_identity_with(
        &self,
        model: &ModelRef,
        configuration: &ModelConfiguration,
    ) -> Result<Selection> {
        validate_provider_id(&model.provider)?;
        if catalog::find(&model.provider, &model.model).is_some() {
            return self.resolve_saved(&SavedSelection {
                provider: model.provider.clone(),
                model: model.model.clone(),
                endpoint: None,
                wire: None,
                api_key_env: None,
                gateway: Default::default(),
                context_window_tokens: None,
                max_output_tokens: None,
                image_input: false,
            });
        }
        if let Some(route) = configuration
            .custom
            .iter()
            .find(|route| route.provider == model.provider && route.model == model.model)
        {
            return self.resolve_saved(route);
        }
        Err(RouteNotConfigured(model.clone()).into())
    }

    pub fn options(&self) -> Result<Vec<Selection>> {
        self.options_with(&self.configuration()?)
    }

    fn options_with(&self, configuration: &ModelConfiguration) -> Result<Vec<Selection>> {
        let mut options = catalog::models()
            .iter()
            .map(|entry| {
                self.resolve_identity_with(
                    &ModelRef {
                        provider: entry.provider.into(),
                        model: entry.id.into(),
                    },
                    configuration,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        for route in &configuration.custom {
            options.push(self.resolve_saved(route)?);
        }
        Ok(options)
    }

    pub fn choices(&self, credentials: &CredentialStore) -> Result<Vec<ModelChoice>> {
        self.choices_with(&self.configuration()?, credentials)
    }

    /// Capture all routes and effective preferences from the same configuration.
    /// Unavailable scoped routes remain visible; invalid patterns fail explicitly.
    pub fn selection_choices(&self, credentials: &CredentialStore) -> Result<ModelChoices> {
        let configuration = self.configuration()?;
        let all = self.choices_with(&configuration, credentials)?;
        let preferred = self
            .effective_scope(&configuration)
            .map(|entries| {
                scope::indices(&entries, &all).map(|indices| {
                    indices
                        .into_iter()
                        .map(|index| all[index].selected.identity())
                        .collect()
                })
            })
            .transpose()?;
        Ok(ModelChoices {
            all,
            preferred,
            default: configuration.default,
        })
    }

    /// Edit the saved defaults even when --models owns this invocation's rotation.
    pub fn scope_choices(&self, credentials: &CredentialStore) -> Result<ModelScopeChoices> {
        let configuration = self.configuration()?;
        let all = self.choices_with(&configuration, credentials)?;
        let saved = configuration
            .scope
            .map(|entries| scope::checklist(&entries, &all));
        Ok(ModelScopeChoices {
            all,
            saved,
            invocation_override: self.scope_override.is_some(),
        })
    }

    /// Ordered scope choices for cycling. Missing keys are retained as metadata;
    /// the cycling policy excludes them, without widening an unavailable scope.
    pub fn cycle_choices(&self, credentials: &CredentialStore) -> Result<Vec<ModelChoice>> {
        let configuration = self.configuration()?;
        let choices = self.choices_with(&configuration, credentials)?;
        match self.effective_scope(&configuration) {
            Some(entries) => scope::resolve(&entries, choices),
            None => Ok(choices),
        }
    }

    fn effective_scope(&self, configuration: &ModelConfiguration) -> Option<Vec<ModelScopeEntry>> {
        match &self.scope_override {
            Some(patterns) if patterns.is_empty() => None,
            Some(patterns) => Some(
                patterns
                    .iter()
                    .cloned()
                    .map(ModelScopeEntry::Pattern)
                    .collect(),
            ),
            None => configuration
                .scope
                .as_ref()
                .map(|entries| entries.iter().map(ModelScopeEntry::configured).collect()),
        }
    }

    fn choices_with(
        &self,
        configuration: &ModelConfiguration,
        credentials: &CredentialStore,
    ) -> Result<Vec<ModelChoice>> {
        self.options_with(configuration)?
            .into_iter()
            .map(|selected| {
                let label = catalog::find(&selected.provider, &selected.model)
                    .map_or("Custom endpoint", |entry| entry.label);
                let credential =
                    credentials.status(&selected.provider, selected.api_key_env.as_deref())?;
                Ok(ModelChoice {
                    selected,
                    label,
                    credential,
                })
            })
            .collect()
    }

    fn configuration(&self) -> Result<ModelConfiguration> {
        Ok(read_json(&self.root.join("models.json"))?.unwrap_or_default())
    }

    fn resolve_saved(&self, saved: &SavedSelection) -> Result<Selection> {
        validate_configured_provider(&saved.provider)?;
        ensure!(
            saved.context_window_tokens != Some(0),
            "context window must be greater than zero"
        );
        ensure!(
            saved.max_output_tokens != Some(0),
            "maximum output tokens must be greater than zero"
        );
        if let Some(model) = catalog::find(&saved.provider, &saved.model) {
            ensure!(
                saved.endpoint.is_none()
                    && saved.wire.is_none()
                    && saved.api_key_env.is_none()
                    && saved.gateway.is_empty()
                    && !saved.image_input
                    && saved.context_window_tokens.is_none()
                    && saved.max_output_tokens.is_none(),
                "catalog model route cannot be overridden; use a custom provider identifier"
            );
            return Ok(Selection {
                provider: saved.provider.clone(),
                model: saved.model.clone(),
                endpoint: model.endpoint.into(),
                wire: catalog_http_wire(model.wire),
                api_key_env: Some(model.api_key_env.into()),
                gateway: None,
                max_output_tokens: model.max_output_tokens,
                context_window_tokens: Some(model.context_window),
                requires_key: true,
                image_input: model.image_input,
                capabilities: model.capabilities,
            });
        }
        validate_custom_namespace(&saved.provider)?;
        let endpoint = saved
            .endpoint
            .as_deref()
            .context("unknown model; supply --endpoint and --wire to configure a custom route")?;
        let wire = saved.wire.context("custom route requires --wire")?;
        let wire = match wire {
            Wire::ChatCompletions => HttpWire::ChatCompletions,
            Wire::OpenRouterChat => HttpWire::OpenRouterChat,
            Wire::LlamaCppNoThinking => HttpWire::LlamaCppNoThinking,
            Wire::AnthropicMessages => HttpWire::AnthropicMessages,
            Wire::OpenAiResponses => HttpWire::OpenAiResponses,
            Wire::GeminiGenerateContent => HttpWire::GeminiGenerateContent,
        };
        let endpoint = HttpModelService::resolve_endpoint(endpoint, wire)
            .context("invalid custom endpoint")?;
        ensure!(!saved.model.is_empty(), "model ID is empty");
        if let Some(name) = &saved.api_key_env {
            ensure!(
                !name.is_empty() && !name.contains(['=', '\0']),
                "--api-key-env requires an environment variable name, not an assignment"
            );
        }
        saved.gateway.bind(&endpoint, wire)?;
        Ok(Selection {
            provider: saved.provider.clone(),
            model: saved.model.clone(),
            endpoint,
            wire,
            api_key_env: saved.api_key_env.clone(),
            gateway: (!saved.gateway.is_empty()).then(|| Arc::new(saved.gateway.clone())),
            max_output_tokens: saved.max_output_tokens.unwrap_or(8192),
            context_window_tokens: saved.context_window_tokens,
            requires_key: saved.api_key_env.is_some(),
            image_input: saved.image_input,
            capabilities: catalog::ModelCapabilities::conservative(),
        })
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match crate::file_io::open_regular(path) {
        Ok(file) => Ok(Some(
            serde_json::from_reader(io::BufReader::new(file))
                .with_context(|| format!("invalid {}", path.display()))?,
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn desktop_route(endpoint: &str) -> SavedSelection {
        SavedSelection {
            provider: "desktop".into(),
            model: "qwen".into(),
            endpoint: Some(endpoint.into()),
            wire: Some(Wire::ChatCompletions),
            api_key_env: None,
            gateway: Default::default(),
            context_window_tokens: None,
            max_output_tokens: None,
            image_input: false,
        }
    }

    #[test]
    fn default_reasoning_is_independent_of_model_and_rotation_writes() {
        let root =
            std::env::temp_dir().join(format!("ion-default-reasoning-{}", uuid::Uuid::now_v7()));
        let store = ModelStore::new(root.clone());
        assert_eq!(store.saved_default_reasoning().unwrap(), None);
        let saved = store
            .save_default(&desktop_route("http://localhost:1234/v1"))
            .unwrap();
        let scope = vec![ModelScopeEntry::Identity(saved.identity())];
        store.save_scope(Some(scope.clone())).unwrap();
        store.save_default_reasoning(Reasoning::Medium).unwrap();
        let config = store.configuration().unwrap();
        assert_eq!(config.default, Some(saved.identity()));
        assert_eq!(config.scope, Some(scope));
        store.save_scope(None).unwrap();
        store.save_default_identity(saved.identity()).unwrap();
        assert_eq!(
            store.saved_default_reasoning().unwrap(),
            Some(Reasoning::Medium)
        );
        assert!(
            store
                .save_default_reasoning(Reasoning::BudgetTokens(0))
                .is_err()
        );
        assert_eq!(
            store.saved_default_reasoning().unwrap(),
            Some(Reasoning::Medium)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn built_in_namespaces_are_only_for_catalog_routes() {
        let store = ModelStore::new(PathBuf::new());
        let mut route = desktop_route("http://localhost:1234/v1");
        for model in catalog::models() {
            route.provider = model.provider.into();
            assert!(
                store
                    .resolve_saved(&route)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("reserved")
            );
            let selected = store
                .resolve_identity(&ModelRef {
                    provider: model.provider.into(),
                    model: model.id.into(),
                })
                .unwrap();
            assert!(selected.validate_route_authority().is_ok());
        }
    }

    #[test]
    fn host_checks_public_sdk_route_fields_before_binding_catalog_credentials() {
        let host = crate::Host::new(PathBuf::new(), PathBuf::new());
        let model = catalog::models()
            .iter()
            .find(|model| model.provider == "openai")
            .unwrap();
        let exact = host
            .models()
            .resolve_identity(&ModelRef {
                provider: model.provider.into(),
                model: model.id.into(),
            })
            .unwrap();
        let tools = std::sync::Arc::new(ion_core::ToolSet::new([]));
        assert!(host.agent(&exact, tools.clone()).is_ok());
        let endpoint = "http://127.0.0.1:9/v1/chat/completions".to_owned();
        let mismatches = [
            Selection {
                endpoint: endpoint.clone(),
                ..exact.clone()
            },
            Selection {
                wire: HttpWire::ChatCompletions,
                ..exact.clone()
            },
            Selection {
                api_key_env: Some("SYNTHETIC_GATEWAY_KEY".into()),
                ..exact.clone()
            },
            Selection {
                requires_key: false,
                ..exact.clone()
            },
        ];
        for invalid in mismatches {
            assert!(
                host.agent(&invalid, tools.clone())
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("catalog endpoint")
            );
        }
        let shared_namespace = Selection {
            model: "not-a-catalog-model".into(),
            endpoint,
            ..exact
        };
        assert!(
            host.agent(&shared_namespace, tools)
                .err()
                .unwrap()
                .to_string()
                .contains("reserved")
        );
    }

    #[test]
    fn custom_route_rejects_invalid_environment_names_without_echoing_them() {
        let store = ModelStore::new(PathBuf::new());
        let mut route = desktop_route("http://localhost:1234/v1");
        for invalid in ["", "ION_TEST_KEY=private-value", "bad\0name"] {
            route.api_key_env = Some(invalid.into());
            let error = store
                .resolve_saved(&route)
                .err()
                .expect("invalid name accepted");
            assert_eq!(
                error.to_string(),
                "--api-key-env requires an environment variable name, not an assignment"
            );
        }
        route.api_key_env = Some("ION_TEST_KEY".into());
        assert!(store.resolve_saved(&route).unwrap().requires_key);
    }

    #[test]
    fn custom_route_uses_transport_endpoint_policy() {
        let root = std::env::temp_dir().join(format!("ion-endpoint-policy-{}", std::process::id()));
        let store = ModelStore::new(root);
        let mut route = SavedSelection {
            provider: "desktop".into(),
            model: "local".into(),
            endpoint: Some("http://localhost:1234/v1/chat/completions".into()),
            wire: Some(Wire::ChatCompletions),
            api_key_env: None,
            gateway: Default::default(),
            context_window_tokens: None,
            max_output_tokens: None,
            image_input: false,
        };
        assert!(!store.resolve_saved(&route).unwrap().requires_key);
        route.wire = Some("openrouter-chat".parse().unwrap());
        assert_eq!(
            serde_json::to_string(&route.wire).unwrap(),
            "\"openrouter-chat\""
        );
        assert!(matches!(
            serde_json::from_str::<Option<Wire>>("\"openrouter-chat\"").unwrap(),
            Some(Wire::OpenRouterChat)
        ));
        assert_eq!(
            store.resolve_saved(&route).unwrap().wire,
            HttpWire::OpenRouterChat
        );
        route.endpoint = Some("https://localhost/v1/chat/completions".into());
        assert!(!store.resolve_saved(&route).unwrap().requires_key);
        route.endpoint = Some("http://desktop:8080/v1/chat/completions".into());
        assert!(!store.resolve_saved(&route).unwrap().requires_key);
        route.endpoint = Some("https://example.com/v1/chat/completions".into());
        assert!(!store.resolve_saved(&route).unwrap().requires_key);
        route.endpoint = Some("https://example.com/v1/chat/completions?token=hidden".into());
        assert!(store.resolve_saved(&route).is_err());
    }

    #[test]
    fn responses_custom_route_round_trips() {
        let store = ModelStore::new(std::env::temp_dir().join("ion-responses-route"));
        let mut route = desktop_route("https://api.example.com/prefix/v1/");
        route.wire = Some("openai-responses".parse().unwrap());
        let serialized = serde_json::to_string(&route).unwrap();
        assert!(serialized.contains("\"openai-responses\""));
        let route: SavedSelection = serde_json::from_str(&serialized).unwrap();
        let selected = store.resolve_saved(&route).unwrap();
        assert_eq!(selected.wire, HttpWire::OpenAiResponses);
        assert_eq!(
            selected.endpoint,
            "https://api.example.com/prefix/v1/responses"
        );
        assert_eq!(
            HttpModelService::resolve_endpoint(&selected.endpoint, selected.wire).unwrap(),
            selected.endpoint
        );
    }

    #[test]
    fn known_openai_selection_uses_responses_without_route_configuration() {
        let root =
            std::env::temp_dir().join(format!("ion-openai-default-{}", uuid::Uuid::now_v7()));
        let store = ModelStore::new(root.clone());
        let credentials = CredentialStore::new(root.join("credentials"));
        for (model, context_window) in [
            ("gpt-6.2-sol", 1_050_000),
            ("gpt-6.2-astra", 1_050_000),
            ("gpt-6.1-terra", 1_050_000),
            ("gpt-6-luna", 1_050_000),
            ("gpt-5.6-sol", 1_050_000),
            ("gpt-5.5", 1_050_000),
            ("gpt-5.4-mini", 400_000),
            ("gpt-5.4", 1_050_000),
        ] {
            let saved = SavedSelection {
                provider: "openai".into(),
                model: model.into(),
                endpoint: None,
                wire: None,
                api_key_env: None,
                gateway: Default::default(),
                context_window_tokens: None,
                max_output_tokens: None,
                image_input: false,
            };
            let selected = store.save_default(&saved).unwrap();
            let reopened = ModelStore::new(root.clone());
            for selected in [
                selected,
                reopened
                    .choose(
                        Some(ModelRef {
                            provider: "openai".into(),
                            model: model.into(),
                        }),
                        None,
                        &credentials,
                    )
                    .unwrap(),
                reopened.choose(None, None, &credentials).unwrap(),
                reopened
                    .choose(
                        None,
                        Some(ModelRef {
                            provider: "openai".into(),
                            model: model.into(),
                        }),
                        &credentials,
                    )
                    .unwrap(),
            ] {
                assert_eq!(selected.wire, HttpWire::OpenAiResponses);
                assert_eq!(selected.endpoint, "https://api.openai.com/v1/responses");
                assert_eq!(selected.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
                assert!(selected.requires_key && selected.image_input);
                assert_eq!(selected.context_window_tokens, Some(context_window));
                assert_eq!(selected.max_output_tokens, 128_000);
                assert!(selected.capabilities.prompt_cache.usage_details);
            }
        }
        assert!(store.configuration().unwrap().custom.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn human_patterns_resolve_canonical_routes_without_rewriting_exact_state() {
        let root = std::env::temp_dir().join(format!("ion-model-pattern-{}", uuid::Uuid::now_v7()));
        let store = ModelStore::new(root.clone());
        let credentials = CredentialStore::new(root.join("credentials"));
        let mut route = desktop_route("http://localhost:8080/v1");
        route.model = "vendor/alpha-latest:high".into();
        let exact = store.save_default(&route).unwrap().identity();
        let publication = root.join("models.json");
        let before = fs::read(&publication).unwrap();
        for (text, provider) in [
            ("alpha", None),
            ("DESKTOP/ALPHA", None),
            ("vendor/alpha-latest:high", Some("desktop")),
        ] {
            assert_eq!(
                store
                    .resolve_pattern(text, provider, &credentials)
                    .unwrap()
                    .identity(),
                exact
            );
        }
        assert_eq!(fs::read(&publication).unwrap(), before);
        assert!(
            store
                .resolve_identity(&ModelRef {
                    provider: "desktop".into(),
                    model: "alpha".into()
                })
                .is_err()
        );
        assert!(
            store
                .choose(
                    None,
                    Some(ModelRef {
                        provider: "desktop".into(),
                        model: "alpha".into()
                    }),
                    &credentials
                )
                .is_err()
        );
        let mut configuration: ModelConfiguration = serde_json::from_slice(&before).unwrap();
        configuration.custom.clear();
        write_json(&publication, &configuration, Visibility::Private).unwrap();
        assert!(store.choose(None, None, &credentials).is_err());
        fs::write(&publication, b"not JSON").unwrap();
        assert_eq!(
            store
                .resolve_pattern("openai/gpt-5.5", None, &credentials)
                .unwrap()
                .model,
            "gpt-5.5"
        );
        assert_eq!(
            store
                .resolve_pattern("gpt-5.5", Some("openai"), &credentials)
                .unwrap()
                .model,
            "gpt-5.5"
        );
        assert!(
            store
                .resolve_pattern("gpt", Some("openai"), &credentials)
                .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn catalog_capabilities_are_explicit_and_custom_routes_are_conservative() {
        let root =
            std::env::temp_dir().join(format!("ion-model-capabilities-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let store = ModelStore::new(root.clone());

        let claude = store
            .resolve_identity(&ModelRef {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
            })
            .unwrap();
        for id in ["claude-fable-5-2", "claude-haiku-5-5"] {
            let selected = store
                .resolve_identity(&ModelRef {
                    provider: "anthropic".into(),
                    model: id.into(),
                })
                .unwrap();
            assert_eq!(selected.wire, HttpWire::AnthropicMessages);
            assert_eq!(selected.endpoint, "https://api.anthropic.com/v1/messages");
            assert_eq!(selected.api_key_env.as_deref(), Some("ANTHROPIC_API_KEY"));
            assert!(selected.requires_key && selected.image_input);
            assert_eq!(selected.context_window_tokens, Some(1_000_000));
            assert_eq!(selected.max_output_tokens, 128_000);
            assert!(
                selected
                    .capabilities
                    .context_mutation
                    .inline_tool_definitions
            );
        }
        let openrouter = store
            .resolve_identity(&ModelRef {
                provider: "openrouter".into(),
                model: "openai/gpt-5.4".into(),
            })
            .unwrap();
        assert_eq!(openrouter.wire, HttpWire::OpenRouterChat);
        let gemini = store
            .resolve_identity(&ModelRef {
                provider: "google".into(),
                model: "gemini-4-neon".into(),
            })
            .unwrap();
        assert_eq!(gemini.wire, HttpWire::GeminiGenerateContent);
        assert_eq!(
            gemini.endpoint,
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(gemini.api_key_env.as_deref(), Some("GEMINI_API_KEY"));
        assert!(gemini.requires_key && gemini.image_input);
        assert_eq!(gemini.context_window_tokens, Some(1_048_576));
        assert_eq!(gemini.max_output_tokens, 65_536);
        assert_eq!(
            gemini.capabilities,
            catalog::ModelCapabilities::conservative()
        );
        assert!(claude.capabilities.context_mutation.mid_conversation_system);
        assert!(claude.capabilities.context_mutation.mid_conversation_tools);
        assert_eq!(
            claude.capabilities.prompt_cache.lifetime,
            catalog::PromptCacheLifetime::Fixed {
                default_seconds: 300,
                extended_seconds: Some(3600),
            }
        );

        let custom = store
            .resolve_saved(&SavedSelection {
                provider: "custom".into(),
                model: "unknown".into(),
                endpoint: Some("https://example.com/v1/chat/completions".into()),
                wire: Some(Wire::ChatCompletions),
                api_key_env: None,
                gateway: Default::default(),
                context_window_tokens: None,
                max_output_tokens: None,
                image_input: false,
            })
            .unwrap();
        assert_eq!(
            custom.capabilities,
            catalog::ModelCapabilities::conservative()
        );
        assert_eq!(custom.context_window_tokens, None);
        assert_eq!(custom.max_output_tokens, 8192);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn invalid_capacity_overrides_preserve_the_configured_route() {
        let root = std::env::temp_dir().join(format!("ion-model-limits-{}", uuid::Uuid::now_v7()));
        let store = ModelStore::new(root.clone());
        let route = desktop_route("http://localhost:8080/v1");
        store.save_default(&route).unwrap();
        let publication = root.join("models.json");
        let before = fs::read(&publication).unwrap();
        let catalog = SavedSelection {
            provider: "anthropic".into(),
            model: "claude-opus-5-5".into(),
            endpoint: None,
            wire: None,
            ..route.clone()
        };
        for invalid in [
            SavedSelection {
                context_window_tokens: Some(0),
                ..route.clone()
            },
            SavedSelection {
                max_output_tokens: Some(0),
                ..route.clone()
            },
            SavedSelection {
                context_window_tokens: Some(50_000),
                ..catalog.clone()
            },
            SavedSelection {
                max_output_tokens: Some(1234),
                ..catalog
            },
            SavedSelection {
                endpoint: None,
                wire: None,
                context_window_tokens: Some(50_000),
                ..route.clone()
            },
            SavedSelection {
                endpoint: None,
                wire: None,
                max_output_tokens: Some(1234),
                ..route.clone()
            },
        ] {
            assert!(store.save_default(&invalid).is_err());
            assert_eq!(fs::read(&publication).unwrap(), before);
        }
        let mut configuration: serde_json::Value = serde_json::from_slice(&before).unwrap();
        configuration["custom"][0]["context_window_token"] = 50_000.into();
        fs::write(&publication, serde_json::to_vec(&configuration).unwrap()).unwrap();
        assert!(
            store
                .resolve_identity(&ModelRef {
                    provider: route.provider,
                    model: route.model,
                })
                .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_default_publication_preserves_the_previous_custom_route() {
        let root = std::env::temp_dir().join(format!("ion-model-atomic-{}", uuid::Uuid::now_v7()));
        let store = ModelStore::new(root.clone());
        let mut route = desktop_route("http://localhost:8080/v1");
        let first = store.save_default(&route).unwrap();
        let publication = root.join("models.json");
        let backup = root.join("backup.json");
        fs::rename(&publication, &backup).unwrap();
        fs::create_dir(&publication).unwrap();
        route.endpoint = Some("http://localhost:9090/v1".into());
        assert!(store.save_default(&route).is_err());
        fs::remove_dir(&publication).unwrap();
        fs::rename(&backup, &publication).unwrap();
        let reopened = ModelStore::new(root.clone());
        assert_eq!(
            reopened
                .resolve_identity(&first.identity())
                .unwrap()
                .endpoint,
            first.endpoint
        );
        assert_eq!(
            reopened
                .choose(None, None, &CredentialStore::new(root.join("credentials")))
                .unwrap()
                .endpoint,
            first.endpoint
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_provider_ids_cannot_replace_a_usable_default() {
        let root = std::env::temp_dir().join(format!("ion-model-id-{}", uuid::Uuid::now_v7()));
        let store = ModelStore::new(root.clone());
        let mut route = desktop_route("http://localhost:8080/v1");
        let first = store.save_default(&route).unwrap();
        let too_long = "a".repeat(65);
        for provider in ["", "Desktop", "bad/name", "café", too_long.as_str()] {
            route.provider = provider.into();
            assert!(store.save_default(&route).is_err(), "accepted {provider:?}");
            assert!(store.resolve_saved(&route).is_err());
            let credentials = CredentialStore::new(root.join("credentials"));
            assert_eq!(
                credentials
                    .status(provider, Some(""))
                    .unwrap_err()
                    .to_string(),
                "invalid provider identifier"
            );
            assert!(credentials.resolver(provider, None).is_err());
            assert_eq!(
                store
                    .choose(None, None, &CredentialStore::new(root.join("credentials")))
                    .unwrap()
                    .identity(),
                first.identity()
            );
        }
        assert!(!root.join("credentials").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_model_saves_retain_each_route_and_a_resolvable_default() {
        let root = std::env::temp_dir().join(format!("ion-model-writers-{}", uuid::Uuid::now_v7()));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let writers = (0..8)
            .map(|index| {
                let root = root.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let route = SavedSelection {
                        model: format!("local-{index}"),
                        ..desktop_route(&format!("http://localhost:{}/v1", 8080 + index))
                    };
                    barrier.wait();
                    ModelStore::new(root).save_default(&route).unwrap()
                })
            })
            .collect::<Vec<_>>();
        let saved = writers
            .into_iter()
            .map(|writer| writer.join().unwrap())
            .collect::<Vec<_>>();
        let store = ModelStore::new(root.clone());
        for selected in &saved {
            assert_eq!(
                store
                    .resolve_identity(&selected.identity())
                    .unwrap()
                    .endpoint,
                selected.endpoint
            );
        }
        let default = store
            .choose(None, None, &CredentialStore::new(root.join("credentials")))
            .unwrap();
        assert!(saved.iter().any(|selected| {
            selected.identity() == default.identity() && selected.endpoint == default.endpoint
        }));
        assert_eq!(store.configuration().unwrap().custom.len(), saved.len());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resumed_custom_route_survives_a_new_global_default() {
        let root = std::env::temp_dir().join(format!("ion-model-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let store = ModelStore::new(root.clone());
        let custom: SavedSelection = serde_json::from_value(serde_json::json!({
            "provider": "desktop",
            "model": "qwen",
            "endpoint": "http://127.0.0.1:8080/v1/chat/completions",
            "wire": "llama-cpp-no-thinking",
            "api_key_env": null,
            "image_input": false,
            "context_window_tokens": 50_000,
            "max_output_tokens": 1234,
        }))
        .unwrap();
        store.save_default(&custom).unwrap();
        store
            .save_default(&SavedSelection {
                provider: "desktop".into(),
                model: "qwen".into(),
                endpoint: None,
                wire: None,
                api_key_env: None,
                gateway: Default::default(),
                context_window_tokens: None,
                max_output_tokens: None,
                image_input: false,
            })
            .unwrap();
        store
            .save_default(&SavedSelection {
                provider: "openrouter".into(),
                model: "deepseek/deepseek-v4.1-flash".into(),
                endpoint: None,
                wire: None,
                api_key_env: None,
                gateway: Default::default(),
                context_window_tokens: None,
                max_output_tokens: None,
                image_input: false,
            })
            .unwrap();
        let credentials = CredentialStore::new(root.join("credentials"));
        let store = ModelStore::new(root.clone());
        let selected = store
            .choose(
                None,
                Some(ModelRef {
                    provider: "desktop".into(),
                    model: "qwen".into(),
                }),
                &credentials,
            )
            .unwrap();
        assert_eq!(
            selected.endpoint,
            "http://127.0.0.1:8080/v1/chat/completions"
        );
        assert!(
            store
                .options()
                .unwrap()
                .iter()
                .any(|option| option.provider == "desktop")
        );
        fs::remove_dir_all(root).unwrap();
        assert_eq!(selected.context_window_tokens, Some(50_000));
        assert_eq!(selected.max_output_tokens, 1234);
    }
}
