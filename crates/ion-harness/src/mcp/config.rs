use std::{collections::BTreeMap, io, path::PathBuf};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use thiserror::Error;
use url::{Host, Url};

use crate::{config::IonHome, file::read_regular};

crate::object::deserialize_object!(Stdio, HttpInput, File);

const CONFIG_LIMIT: u64 = 1024 * 1024;
const MAX_SERVERS: usize = 32;

#[derive(Debug, Error)]
pub enum McpConfigError {
    #[error(transparent)]
    Home(#[from] crate::config::ConfigError),
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("invalid MCP configuration: {0}")]
    Invalid(&'static str),
    #[error(
        "invalid MCP configuration: invalid JSON or server settings at line {line}, column {column}"
    )]
    Json { line: usize, column: usize },
}

#[derive(Clone, Default)]
pub struct McpConfig {
    pub(super) servers: BTreeMap<String, Server>,
}

#[derive(Clone)]
pub(super) enum Server {
    Stdio(Stdio),
    Http(Http),
}

#[derive(Clone, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub(super) struct Stdio {
    #[serde(rename = "transport", default)]
    _transport: StdioTag,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub env_allow: Vec<String>,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum StdioTag {
    #[default]
    Stdio,
}

#[derive(Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
struct HttpInput {
    #[serde(rename = "transport", default)]
    _transport: HttpTag,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    bearer_env: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum HttpTag {
    #[default]
    Http,
}

#[derive(Clone)]
pub(super) struct Http {
    pub url: Url,
    pub headers: HeaderMap,
    pub bearer_env: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Input {
    Stdio(Stdio),
    Http(HttpInput),
}

#[derive(Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
struct File {
    servers: BTreeMap<String, Input>,
}

impl McpConfig {
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    pub fn resolve() -> Result<Self, McpConfigError> {
        Self::load(&IonHome::resolve()?)
    }

    pub fn load(home: &IonHome) -> Result<Self, McpConfigError> {
        let path = home.path().join("mcp.json");
        read_regular(&path, CONFIG_LIMIT)
            .and_then(|buf| match buf {
                Some(buf) => Self::from_json(&buf)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
                None => Ok(Self::default()),
            })
            .map_err(|source| McpConfigError::Io { path, source })
    }

    pub fn from_json(buf: &[u8]) -> Result<Self, McpConfigError> {
        if buf.len() as u64 > CONFIG_LIMIT {
            return Err(invalid("file exceeds 1 MiB"));
        }
        // Serde's error text can include private header values or environment entries.
        let buf = buf.strip_prefix(b"\xef\xbb\xbf").unwrap_or(buf);
        let File { servers } = serde_json::from_slice(buf).map_err(|err| McpConfigError::Json {
            line: err.line(),
            column: err.column(),
        })?;
        if servers.len() > MAX_SERVERS {
            return Err(invalid("too many servers"));
        }
        let mut cfg = Self::default();
        for (name, input) in servers {
            if name.is_empty()
                || name.len() > 48
                || name.contains("__")
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            {
                return Err(invalid("invalid server name"));
            }
            let server = match input {
                Input::Stdio(cfg) => {
                    cfg.validate()?;
                    Server::Stdio(cfg)
                }
                Input::Http(cfg) => Server::Http(cfg.validate()?),
            };
            cfg.servers.insert(name, server);
        }
        Ok(cfg)
    }
}

impl Server {
    pub(super) fn fingerprint(&self, env: &crate::ChildEnv) -> String {
        use serde_json::json;
        use sha2::{Digest, Sha256};

        let cfg = match self {
            Self::Stdio(cfg) => json!([
                "stdio",
                cfg.command,
                cfg.args,
                cfg.env,
                cfg.cwd.as_ref().map(|p| p.as_os_str().as_encoded_bytes()),
                env.clone().with_allow(&cfg.env_allow).fingerprint()
            ]),
            Self::Http(cfg) => {
                let mut headers: Vec<_> = cfg
                    .headers
                    .iter()
                    .map(|(name, val)| (name.as_str(), val.as_bytes()))
                    .collect();
                headers.sort_unstable();
                json!(["http", cfg.url.as_str(), headers, cfg.bearer_env])
            }
        };
        format!("{:x}", Sha256::digest(cfg.to_string()))
    }
}

impl Stdio {
    fn validate(&self) -> Result<(), McpConfigError> {
        if self.command.trim().is_empty()
            || self.command.contains('\0')
            || self.args.iter().any(|s| s.contains('\0'))
            || self.env.values().any(|s| s.contains('\0'))
            || self.env.keys().chain(&self.env_allow).any(|s| !env_name(s))
        {
            return Err(invalid("invalid stdio command, arguments, or environment"));
        }
        Ok(())
    }
}

impl HttpInput {
    fn validate(self) -> Result<Http, McpConfigError> {
        let authority = self
            .url
            .split_once("://")
            .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default());
        let url = Url::parse(&self.url).map_err(|_| invalid("invalid HTTP URL"))?;
        let authenticated = self.bearer_env.is_some()
            || !self.headers.is_empty()
            || url.query_pairs().next().is_some();
        let loopback = match url.host() {
            Some(Host::Domain("localhost")) => true,
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
            _ => false,
        };
        if !matches!(url.scheme(), "http" | "https")
            || authority.is_none_or(|s| s.is_empty() || s.contains('@'))
            || self
                .url
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b == b'\\')
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid(
                "MCP URL must use HTTP(S) without userinfo or fragment",
            ));
        }
        if authenticated && url.scheme() == "http" && !loopback {
            return Err(invalid(
                "MCP authentication requires HTTPS or direct loopback",
            ));
        }
        if self.bearer_env.as_deref().is_some_and(|s| !env_name(s)) {
            return Err(invalid("invalid bearer environment variable name"));
        }
        let mut headers = HeaderMap::new();
        for (key, val) in self.headers {
            let name = HeaderName::from_bytes(key.as_bytes())
                .map_err(|_| invalid("invalid header name"))?;
            if matches!(
                name.as_str(),
                "host"
                    | "connection"
                    | "content-length"
                    | "transfer-encoding"
                    | "accept"
                    | "content-type"
                    | "mcp-session-id"
                    | "mcp-protocol-version"
                    | "proxy-authorization"
            ) || headers.contains_key(&name)
                || (self.bearer_env.is_some() && name == reqwest::header::AUTHORIZATION)
            {
                return Err(invalid("reserved or repeated HTTP header"));
            }
            let mut val =
                HeaderValue::from_str(&val).map_err(|_| invalid("invalid header value"))?;
            val.set_sensitive(true);
            headers.insert(name, val);
        }
        Ok(Http {
            url,
            headers,
            bearer_env: self.bearer_env,
        })
    }
}

fn env_name(s: &str) -> bool {
    !s.is_empty() && !s.contains(['=', '\0'])
}

fn invalid(msg: &'static str) -> McpConfigError {
    McpConfigError::Invalid(msg)
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn optional_bounded_regular_config() {
        let dir = tempfile::tempdir().unwrap();
        let home = IonHome::new(dir.path().into());
        assert!(McpConfig::load(&home).unwrap().servers.is_empty());
        let path = dir.path().join("mcp.json");
        let config = dir.path().join("other.json");
        std::fs::write(
            &config,
            br#"{"servers":{"local":{"command":"mcp-server"}}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&config, &path).unwrap();
        assert!(McpConfig::load(&home).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(config, &path).unwrap();
        assert_eq!(McpConfig::load(&home).unwrap().servers.len(), 1);
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_len(CONFIG_LIMIT + 1).unwrap();
        assert!(McpConfig::load(&home).is_err());
    }
}
