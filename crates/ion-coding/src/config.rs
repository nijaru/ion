use std::{
    env,
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
};

use ion_wire::{
    WireError,
    http::{Endpoint, WireFormat},
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::{
    auth::{AuthStatus, AuthStore, CODEX_ENDPOINT, CODEX_PROVIDER_ID},
    file::{nofollow, read_regular},
};

mod metadata;
pub use metadata::CODEX_MODELS;

const CONFIG_LIMIT: u64 = 1024 * 1024;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("set ION_HOME or configure a home directory")]
    NoHome,
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("invalid config JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("no active route; run ion use PROVIDER MODEL")]
    NoRoute,
    #[error("invalid route: {0}")]
    Route(String),
    #[error("missing credential in {0}")]
    Credential(String),
    #[error(transparent)]
    Wire(#[from] WireError),
}

#[derive(Debug, Clone)]
pub struct IonHome(PathBuf);

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    pub input: f64,
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Route {
    pub provider: String,
    pub model: String,
    pub wire: WireFormat,
    pub endpoint: String,
    pub api_key_env: Option<String>,
    pub chat_token_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Pricing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<ion_wire::Effort>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub active: Option<Route>,
    pub routes: Vec<Route>,
    pub compaction: CompactionSettings,
    #[serde(default)]
    pub ui: UiSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub group_tools: bool,
    pub inline_diffs: bool,
    pub show_tokens: bool,
    pub show_cache_hit: bool,
    pub show_thinking: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            group_tools: true,
            inline_diffs: true,
            show_tokens: false,
            show_cache_hit: false,
            show_thinking: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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
pub struct DoctorReport {
    pub active: Option<Route>,
    pub credential: Option<Credential>,
    pub route_error: Option<String>,
    pub codex_auth: AuthStatus,
    pub session_dir: PathBuf,
    pub session_error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Credential {
    pub env: String,
    pub present: bool,
}

#[derive(Debug, Serialize)]
pub struct Provider {
    pub id: &'static str,
    pub wire: WireFormat,
    pub endpoint: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<&'static str>,
}

pub const PROVIDERS: [Provider; 4] = [
    Provider {
        id: "openai",
        wire: WireFormat::Responses,
        endpoint: "https://api.openai.com/v1",
        api_key_env: Some("OPENAI_API_KEY"),
    },
    Provider {
        id: CODEX_PROVIDER_ID,
        wire: WireFormat::CodexResponses,
        endpoint: CODEX_ENDPOINT,
        api_key_env: None,
    },
    Provider {
        id: "anthropic",
        wire: WireFormat::Anthropic,
        endpoint: "https://api.anthropic.com/v1",
        api_key_env: Some("ANTHROPIC_API_KEY"),
    },
    Provider {
        id: "google",
        wire: WireFormat::Gemini,
        endpoint: "https://generativelanguage.googleapis.com/v1beta",
        api_key_env: Some("GEMINI_API_KEY"),
    },
];

impl Provider {
    pub fn find(id: &str) -> Option<&'static Self> {
        PROVIDERS.iter().find(|p| p.id == id)
    }

    pub fn route(&self, model: impl Into<String>) -> Route {
        Route {
            provider: self.id.into(),
            model: model.into(),
            wire: self.wire,
            endpoint: self.endpoint.into(),
            api_key_env: None,
            chat_token_field: None,
            context_window: None,
            pricing: None,
            default_effort: None,
        }
    }

    pub fn is_subscription(&self) -> bool {
        self.id == CODEX_PROVIDER_ID
    }

    pub fn credential(&self) -> Option<Credential> {
        self.api_key_env.map(Credential::check)
    }
}

impl Route {
    fn credential_env(&self) -> Option<&str> {
        self.api_key_env
            .as_deref()
            .or_else(|| Provider::find(&self.provider).and_then(|p| p.api_key_env))
    }

    pub fn credential(&self) -> Result<Option<Credential>, ConfigError> {
        self.endpoint()?;
        Ok(self.credential_env().map(Credential::check))
    }

    fn endpoint(&self) -> Result<Endpoint, ConfigError> {
        if self.context_window == Some(0) {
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
        if self.provider.is_empty()
            || !self
                .provider
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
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
        };
        ep.validate_model(&self.model)?;
        ep.validate()?;
        Ok(ep)
    }
}

impl Credential {
    fn check(name: &str) -> Self {
        Self {
            env: name.into(),
            present: key(name).is_some(),
        }
    }
}

impl DoctorReport {
    pub fn ok(&self) -> bool {
        self.route_error.is_none() && self.session_error.is_none()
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
            Some(buf) => Ok(serde_json::from_slice(&buf)?),
            None => Ok(Config::default()),
        }
    }

    pub fn update_config<T, E: From<ConfigError>>(
        &self,
        update: impl FnOnce(&mut Config) -> Result<T, E>,
    ) -> Result<T, E> {
        ion_core::sqlite::create_private_dir_all(&self.0).map_err(|err| at(&self.0, err))?;
        let path = self.0.join("config.lock");
        let lock = config_lock(&path).map_err(|err| at(&path, err))?;
        lock.lock().map_err(|err| at(&path, err))?;
        let mut cfg = self.load()?;
        let out = update(&mut cfg)?;
        self.save(&cfg)?;
        Ok(out)
    }

    fn save(&self, cfg: &Config) -> Result<(), ConfigError> {
        for route in cfg.active.iter().chain(&cfg.routes) {
            route.endpoint()?;
        }
        let dir = self.sessions();
        ion_core::sqlite::create_private_dir_all(&dir).map_err(|err| at(&dir, err))?;
        let path = self.0.join("config.json");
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

    pub fn resolve_endpoint(&self, route: &Route) -> Result<Endpoint, ConfigError> {
        let mut ep = route.endpoint()?;
        if let Some(env) = route.credential_env() {
            ep.api_key = Some(key(env).ok_or_else(|| ConfigError::Credential(env.into()))?);
        }
        ep.validate()?;
        Ok(ep)
    }

    pub fn doctor(&self) -> DoctorReport {
        let codex_auth = AuthStore::new(self.clone()).status();
        let mut active = None;
        let mut credential = None;
        let route_error = (|| -> Result<(), ConfigError> {
            let route = self.load()?.active.ok_or(ConfigError::NoRoute)?;
            let route = active.insert(route);
            credential = route.credential()?;
            self.resolve_endpoint(route)?;
            if route.provider == CODEX_PROVIDER_ID && !codex_auth.is_usable() {
                return Err(ConfigError::Route(codex_auth.label().into()));
            }
            Ok(())
        })()
        .err()
        .map(|err| err.to_string());
        let session_dir = self.sessions();
        let session_error = tempfile::NamedTempFile::new_in(&session_dir)
            .and_then(tempfile::NamedTempFile::close)
            .err()
            .map(|err| err.to_string());
        DoctorReport {
            active,
            credential,
            route_error,
            codex_auth,
            session_dir,
            session_error,
        }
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

fn key(name: &str) -> Option<String> {
    env::var(name).ok().filter(|s| !s.trim().is_empty())
}

fn at(path: &Path, source: io::Error) -> ConfigError {
    ConfigError::Io {
        path: path.into(),
        source,
    }
}
