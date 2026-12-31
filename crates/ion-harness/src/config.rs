use std::{
    env,
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
};

use ion_ai::{
    WireError,
    http::{Endpoint, WireFormat},
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::{
    auth::{AuthError, CODEX_ENDPOINT, CODEX_PROVIDER_ID, valid_provider_id},
    file::{nofollow, read_regular},
};

mod acp;
mod credential;
mod metadata;
mod routes;
mod search;
pub use acp::{ANTIGRAVITY, AcpPreference, AcpProvider};
pub use credential::{CatalogCredentials, Credential, Credentials};
pub use metadata::{CatalogModel, catalog_models, default_model};
pub use routes::{Connection, ConnectionKey, SavedModel};
pub(crate) use search::search_key;
pub use search::{SearchProvider, SearchRoute, SearchSettings};

crate::object::config_object!(
    Config,
    Pricing,
    CompactionSettings,
    WorktreeSettings,
    UiSettings
);

const CONFIG_LIMIT: u64 = 1024 * 1024;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("set ION_HOME or configure a home directory")]
    NoHome,
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("invalid config JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("no active model; run ion use PROVIDER MODEL")]
    NoRoute,
    #[error("invalid route: {0}")]
    Route(String),
    #[error("Fast mode is unavailable for this route")]
    FastUnavailable,
    #[error("missing credential in {0} or auth.json")]
    Credential(String),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Wire(#[from] WireError),
}

#[derive(Debug, Clone)]
pub struct IonHome(PathBuf);

/// USD per million tokens.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Pricing {
    pub input: f64,
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub provider: String,
    pub model: String,
    pub wire: WireFormat,
    pub endpoint: String,
    pub api_key_env: Option<String>,
    pub chat_token_field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_reasoning: Option<ion_ai::codec::chat::Reasoning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Last runtime limit on selection, not an explicit user override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Pricing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<ion_ai::Effort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled_efforts: Option<Vec<ion_ai::Effort>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, remote = "Self", deny_unknown_fields)]
pub struct Config {
    pub cache_retention: ion_ai::CacheRetention,
    /// Literal provider/model reference, never a query or effort suffix.
    pub default_model: Option<String>,
    /// Last deliberate selection when there is no pinned default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,
    pub providers: Vec<Connection>,
    /// Agent-backed providers have no HTTP wire format or Ion credential.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub acp: Vec<AcpProvider>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub acp_preferences: Vec<AcpPreference>,
    pub enabled_models: Vec<String>,
    pub default_tools: Vec<String>,
    pub search: SearchSettings,
    pub access: crate::Access,
    pub compaction: CompactionSettings,
    #[serde(default)]
    pub ui: UiSettings,
    #[serde(default)]
    pub worktree: WorktreeSettings,
}

impl Config {
    /// Names enabled by saved settings, before launch overrides and MCP discovery.
    pub fn effective_tools(
        &self,
        home: &IonHome,
    ) -> Result<(Vec<String>, crate::SearchStatus), ion_agent::ToolError> {
        let defaults = self.default_tools.join(",");
        let opts = crate::ToolSelection {
            defaults: (!self.default_tools.is_empty()).then_some(defaults.as_str()),
            compact: true,
            access: self.access,
            ..Default::default()
        };
        let mut names = crate::selection::resolve(opts, |name| name == "subagent")?;
        let models = crate::SearchModels::configured(home, self);
        let search = crate::WebTools::new(&self.search, models).status(opts);
        names.retain(|name| *name != "web_search" || search.installed);
        Ok((names.into_iter().map(str::to_owned).collect(), search))
    }

    /// Edit the saved preset without losing unrelated selections.
    pub fn set_optional_tools(&mut self, tools: &[&str], enabled: bool) {
        let mut names: Vec<String> = self
            .default_tools
            .iter()
            .flat_map(|raw| raw.split(','))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect();
        let delta =
            self.default_tools.is_empty() || names.iter().any(|name| name.starts_with(['+', '-']));
        names.retain(|name| !tools.contains(&name.trim_start_matches(['+', '-'])));
        if delta {
            for name in tools {
                if crate::selection::stock_names().any(|n| n == *name) != enabled {
                    let prefix = if enabled { "+" } else { "-" };
                    names.push(format!("{prefix}{name}"));
                }
            }
        } else if enabled {
            names.extend(tools.iter().map(|name| (*name).to_owned()));
        } else if names.is_empty() {
            // An empty stored list means the stock preset. Preserve an explicitly empty
            // allowlist when removing its only tool.
            names = crate::selection::stock_names()
                .map(|name| format!("-{name}"))
                .collect();
        }
        self.default_tools = names;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self", deny_unknown_fields)]
pub struct WorktreeSettings {
    pub enabled: bool,
    pub dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self", deny_unknown_fields)]
pub struct UiSettings {
    pub input_history: bool,
    pub group_tools: bool,
    pub inline_diffs: bool,
    pub show_tokens: bool,
    pub show_cache_hit: bool,
    pub show_ttft: bool,
    pub show_tps: bool,
    pub show_thinking: bool,
    pub fullscreen: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            input_history: true,
            group_tools: true,
            inline_diffs: false,
            show_tokens: false,
            show_cache_hit: false,
            show_ttft: false,
            show_tps: false,
            show_thinking: false,
            fullscreen: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self", deny_unknown_fields)]
pub struct CompactionSettings {
    pub enabled: bool,
    pub hints: bool,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
    pub context_window: Option<u64>,
    pub model: Option<String>,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            hints: false,
            reserve_tokens: 16384,
            keep_recent_tokens: 20000,
            context_window: None,
            model: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Provider {
    pub id: &'static str,
    pub wire: WireFormat,
    pub endpoint: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_token_field: Option<&'static str>,
}

pub const PROVIDERS: [Provider; 8] = [
    Provider {
        id: "openai",
        wire: WireFormat::Responses,
        endpoint: "https://api.openai.com/v1",
        api_key_env: Some("OPENAI_API_KEY"),
        chat_token_field: None,
    },
    Provider {
        id: CODEX_PROVIDER_ID,
        wire: WireFormat::CodexResponses,
        endpoint: CODEX_ENDPOINT,
        api_key_env: None,
        chat_token_field: None,
    },
    Provider {
        id: "anthropic",
        wire: WireFormat::Anthropic,
        endpoint: "https://api.anthropic.com/v1",
        api_key_env: Some("ANTHROPIC_API_KEY"),
        chat_token_field: None,
    },
    Provider {
        id: "google",
        wire: WireFormat::Gemini,
        endpoint: "https://generativelanguage.googleapis.com/v1beta",
        api_key_env: Some("GEMINI_API_KEY"),
        chat_token_field: None,
    },
    Provider {
        id: "deepseek",
        wire: WireFormat::ChatCompletions,
        endpoint: "https://api.deepseek.com",
        api_key_env: Some("DEEPSEEK_API_KEY"),
        chat_token_field: Some("max_tokens"),
    },
    Provider {
        id: "openrouter",
        wire: WireFormat::ChatCompletions,
        endpoint: "https://openrouter.ai/api/v1",
        api_key_env: Some("OPENROUTER_API_KEY"),
        chat_token_field: None,
    },
    Provider {
        id: "xiaomi",
        wire: WireFormat::ChatCompletions,
        endpoint: "https://api.xiaomimimo.com/v1",
        api_key_env: Some("XIAOMI_API_KEY"),
        chat_token_field: None,
    },
    Provider {
        id: "meta",
        wire: WireFormat::Responses,
        endpoint: "https://api.meta.ai/v1",
        api_key_env: Some("META_API_KEY"),
        chat_token_field: None,
    },
];

impl Provider {
    pub fn find(id: &str) -> Option<&'static Self> {
        PROVIDERS.iter().find(|p| p.id == id)
    }

    pub fn route(&self, model: impl Into<String>) -> Route {
        Route {
            wire: self.wire,
            chat_token_field: self.chat_token_field.map(str::to_owned),
            ..Route::new(self.id, model, self.endpoint)
        }
    }

    pub fn is_subscription(&self) -> bool {
        self.id == CODEX_PROVIDER_ID
    }
}

impl Route {
    /// Start with an OpenAI-compatible Chat connection and no model overrides.
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        endpoint: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            wire: WireFormat::ChatCompletions,
            endpoint: endpoint.into(),
            api_key_env: None,
            chat_token_field: None,
            chat_reasoning: None,
            context_window: None,
            reported_context_window: None,
            pricing: None,
            default_effort: None,
            enabled_efforts: None,
            fast: false,
        }
    }

    /// Reuse the connection, never another model's limits, pricing or effort.
    pub fn for_model(
        &self,
        model: impl Into<String>,
        reported_context_window: Option<u64>,
    ) -> Self {
        Self {
            reported_context_window,
            ..self.connection().route(model)
        }
    }

    pub fn credential_env(&self) -> Option<&str> {
        self.api_key_env
            .as_deref()
            .or_else(|| Provider::find(&self.provider).and_then(|p| p.api_key_env))
    }

    /// Check a route without resolving or requiring credentials.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.endpoint().map(drop)
    }

    fn endpoint(&self) -> Result<Endpoint, ConfigError> {
        if self.context_window == Some(0) || self.reported_context_window == Some(0) {
            return Err(ConfigError::Route("context window must be positive".into()));
        }
        if let Some(p) = self.pricing
            && [p.input, p.output, p.cache_read, p.cache_write]
                .into_iter()
                .any(|n| !n.is_finite() || n < 0.0)
        {
            return Err(ConfigError::Route(
                "pricing rates must be finite and nonnegative".into(),
            ));
        }
        if !valid_provider_id(&self.provider) {
            return Err(ConfigError::Route("invalid provider ID".into()));
        }
        if let Some(p) = Provider::find(&self.provider)
            && self.endpoint != p.endpoint
        {
            return Err(ConfigError::Route(format!(
                "provider {} is reserved for {}; choose a distinct provider ID for a custom endpoint",
                p.id, p.endpoint
            )));
        }

        if self.provider == CODEX_PROVIDER_ID {
            if self.wire != WireFormat::CodexResponses || self.api_key_env.is_some() {
                return Err(ConfigError::Route(
                    "openai-codex requires codex wire format and does not accept --api-key-env"
                        .into(),
                ));
            }
        } else if self.wire == WireFormat::CodexResponses {
            return Err(ConfigError::Route(
                "codex wire format is reserved for openai-codex".into(),
            ));
        }
        if let Some(env) = &self.api_key_env {
            if PROVIDERS.iter().any(|p| {
                p.id != self.provider && p.api_key_env.is_some_and(|s| s.eq_ignore_ascii_case(env))
            }) {
                return Err(ConfigError::Route(
                    "catalog credentials are reserved for their built-in providers".into(),
                ));
            }
            if !env.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                || !env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(ConfigError::Route(
                    "invalid API key environment variable name".into(),
                ));
            }
        }
        let base_url = Url::parse(&self.endpoint)
            .map_err(|_| ConfigError::Route("invalid endpoint URL".into()))?;
        if base_url.query().is_some() || base_url.fragment().is_some() {
            return Err(ConfigError::Route(
                "endpoint URLs cannot contain a query or fragment".into(),
            ));
        }
        if base_url
            .path()
            .trim_end_matches('/')
            .ends_with("/chat/completions")
        {
            return Err(ConfigError::Route(
                "use the API base URL without /chat/completions (for example, http://localhost:8080/v1)".into(),
            ));
        }
        if self.chat_token_field.is_some() && self.wire != WireFormat::ChatCompletions {
            return Err(ConfigError::Route(
                "chat token field requires chat wire format".into(),
            ));
        }
        let ep = Endpoint {
            wire: self.wire,
            base_url,
            api_key: None,
            headers: vec![],
            chat_token_field: self.chat_token_field.clone(),
            chat_reasoning: self.chat_reasoning,
        };
        ep.validate_model(&self.model)?;
        ep.validate()?;
        Ok(ep)
    }
}

impl IonHome {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn resolve() -> Result<Self, ConfigError> {
        let path = env::var_os("ION_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|path| path.join(".ion")))
            .ok_or(ConfigError::NoHome)?;
        Ok(Self::new(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn sessions(&self) -> PathBuf {
        self.0.join("sessions")
    }

    pub fn load(&self) -> Result<Config, ConfigError> {
        let path = self.0.join("config.json");
        match read_regular(&path, CONFIG_LIMIT).map_err(|err| at(&path, err))? {
            Some(buf) => {
                let buf = buf.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&buf);
                let cfg: Config = serde_json::from_slice(buf)
                    .map_err(|err| at(&path, io::Error::new(io::ErrorKind::InvalidData, err)))?;
                cfg.check_lists().map_err(|err| at(&path, err))?;
                Ok(cfg)
            }
            None => Ok(Config::default()),
        }
    }

    pub fn update_config<T, E: From<ConfigError>>(
        &self,
        update: impl FnOnce(&mut Config) -> Result<T, E>,
    ) -> Result<T, E> {
        ion_session::sqlite::create_private_dir_all(&self.0).map_err(|err| at(&self.0, err))?;
        let path = self.0.join("config.lock");
        let lock = config_lock(&path).map_err(|err| at(&path, err))?;
        lock.lock().map_err(|err| at(&path, err))?;
        let mut cfg = self.load()?;
        let out = update(&mut cfg)?;
        self.save(&cfg)?;
        Ok(out)
    }

    /// Validate all bindings without resolving credentials. Startup and repair
    /// load first so an unused broken route can't block recovery.
    pub fn validate_endpoints(&self, cfg: &Config) -> Result<(), ConfigError> {
        let invalid = |field: &str, err: ConfigError| {
            at(
                &self.0.join("config.json"),
                io::Error::new(io::ErrorKind::InvalidData, format!("{field}: {err}")),
            )
        };
        for (i, provider) in cfg.providers.iter().enumerate() {
            for (j, model) in provider.models.iter().enumerate() {
                provider
                    .resolve(model)
                    .validate()
                    .map_err(|err| invalid(&format!("providers[{i}].models[{j}]"), err))?;
            }
        }
        Ok(())
    }

    fn save(&self, cfg: &Config) -> Result<(), ConfigError> {
        let path = self.0.join("config.json");
        cfg.check_lists().map_err(|err| at(&path, err))?;
        self.validate_endpoints(cfg)?;
        let dir = self.sessions();
        ion_session::sqlite::create_private_dir_all(&dir).map_err(|err| at(&dir, err))?;
        let mut buf = serde_json::to_vec_pretty(cfg)?;
        buf.push(b'\n');
        if buf.len() as u64 > CONFIG_LIMIT {
            return Err(at(&path, io::Error::other("config exceeds the byte limit")));
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&self.0).map_err(|err| at(&path, err))?;
        tmp.write_all(&buf).map_err(|err| at(&path, err))?;
        tmp.as_file().sync_all().map_err(|err| at(&path, err))?;
        tmp.persist(&path).map_err(|err| at(&path, err.error))?;
        #[cfg(unix)]
        File::open(&self.0)
            .and_then(|dir| dir.sync_all())
            .map_err(|err| at(&self.0, err))?;
        Ok(())
    }
}

fn config_lock(path: &Path) -> io::Result<File> {
    let mut opts = nofollow();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.read(true).write(true).create(true).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    Ok(file)
}

fn at(path: &Path, source: io::Error) -> ConfigError {
    ConfigError::Io {
        path: path.into(),
        source,
    }
}
