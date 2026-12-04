use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use ion_wire::SseDecoder;
use reqwest::{
    Client, StatusCode,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue},
    redirect::Policy,
};
use serde_json::Value;

use super::{
    client::{FRAME_LIMIT, Fault, PROTOCOL, Reply, Secrets, decode},
    config,
};

const SESSION: &str = "mcp-session-id";
const VERSION: &str = "mcp-protocol-version";

pub(super) struct Http {
    client: Client,
    cfg: config::Http,
    session: Option<HeaderValue>,
}

impl Http {
    pub fn new(cfg: &config::Http) -> Result<(Self, Secrets), Fault> {
        let mut cfg = cfg.clone();
        let mut secrets = Secrets::default();
        for val in cfg
            .headers
            .values()
            .filter_map(|v| str::from_utf8(v.as_bytes()).ok())
        {
            secrets.header(val);
        }
        if let Some(key) = &cfg.bearer_env {
            let token = std::env::var(key)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .ok_or(Fault("MCP bearer credential is missing"))?;
            let mut val = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| Fault("invalid MCP bearer credential"))?;
            val.set_sensitive(true);
            secrets.add(&token);
            cfg.headers.insert(AUTHORIZATION, val);
        }

        let mut client = Client::builder()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10));
        if cfg.url.scheme() == "http" {
            client = client.no_proxy();
            if cfg.url.host_str() == Some("localhost") {
                client = client.resolve_to_addrs(
                    "localhost",
                    &[
                        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                        SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                    ],
                );
            }
        }
        let client = client
            .build()
            .map_err(|_| Fault("could not build MCP HTTP client"))?;
        Ok((
            Self {
                client,
                cfg,
                session: None,
            },
            secrets,
        ))
    }

    pub async fn exchange(&mut self, msg: &Value, id: Option<u64>) -> Result<Option<Reply>, Fault> {
        let buf = serde_json::to_vec(msg).map_err(|_| Fault("invalid MCP request"))?;
        if buf.len() > FRAME_LIMIT {
            return Err(Fault("MCP request exceeds the byte limit"));
        }
        let mut req = self
            .client
            .post(self.cfg.url.clone())
            .headers(self.cfg.headers.clone())
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .body(buf);
        if msg["method"] != "initialize" {
            req = req.header(VERSION, PROTOCOL);
        }
        if let Some(session) = &self.session {
            req = req.header(SESSION, session);
        }
        let mut resp = req
            .send()
            .await
            .map_err(|_| Fault("MCP HTTP request disconnected"))?;
        if !resp.status().is_success() {
            return Err(match resp.status() {
                StatusCode::NOT_FOUND if self.session.is_some() => {
                    Fault("MCP HTTP session expired")
                }
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    Fault("MCP HTTP authentication failed")
                }
                _ => Fault("MCP server returned an unsuccessful HTTP status"),
            });
        }
        if let Some(val) = resp.headers().get(SESSION) {
            if val.is_empty()
                || val.len() > 1024
                || !val.as_bytes().iter().all(|b| (0x21..=0x7e).contains(b))
            {
                return Err(Fault("invalid MCP HTTP session ID"));
            }
            let mut val = val.clone();
            val.set_sensitive(true);
            self.session = Some(val);
        }
        let Some(id) = id else {
            return if resp.status() == StatusCode::ACCEPTED {
                Ok(None)
            } else {
                Err(Fault("MCP HTTP notification was not accepted"))
            };
        };

        let mime = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .unwrap_or_default()
            .trim();
        let sse = mime.eq_ignore_ascii_case("text/event-stream");
        if !sse && !mime.eq_ignore_ascii_case("application/json") {
            return Err(Fault("unsupported MCP HTTP response content type"));
        }
        if resp
            .content_length()
            .is_some_and(|n| n > FRAME_LIMIT as u64)
        {
            return Err(Fault("MCP HTTP response exceeds the byte limit"));
        }
        let mut seen = 0;
        let mut buf = Vec::new();
        let mut decoder = SseDecoder::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|_| Fault("MCP HTTP response disconnected"))?
        {
            if chunk.len() > FRAME_LIMIT - seen {
                return Err(Fault("MCP HTTP response exceeds the byte limit"));
            }
            seen += chunk.len();
            if sse {
                for ev in decoder.feed(&chunk) {
                    if let Some(reply) = decode(ev.data.as_bytes(), id)? {
                        return Ok(Some(reply));
                    }
                }
            } else {
                buf.extend_from_slice(&chunk);
            }
        }
        if !sse && let Some(reply) = decode(&buf, id)? {
            return Ok(Some(reply));
        }
        Err(Fault("MCP HTTP response ended before a matching reply"))
    }
}
