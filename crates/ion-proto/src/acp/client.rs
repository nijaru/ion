//! ACP v1 client over NDJSON, with optional custody of a spawned agent.

mod options;
pub use options::{ModelSelect, PeerSession};
mod peer;
mod transport;
mod wire;

pub use wire::{
    AgentInfo, AuthMethod, PermissionOption, PermissionRequest, PromptBlock, PromptOutcome,
    SessionUpdate, ToolEvent, ToolPhase,
};

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{
    ProtoError,
    framing::{MAX_LINE_BYTES, QUEUE, encode},
};
use transport::{Call, Shared};

#[derive(Clone)]
pub struct ClientConfig {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Remove inherited variables before applying `env`.
    pub env_remove: Vec<std::ffi::OsString>,
    /// ACP MCP server descriptors, forwarded unchanged on new and load.
    pub mcp_servers: Vec<Value>,
    pub client_name: String,
    pub client_version: String,
    pub request_timeout: Duration,
    pub cancel_timeout: Duration,
    pub permission_policy: PermissionPolicy,
}

impl ClientConfig {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        let cfg = TransportConfig::default();
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            mcp_servers: cfg.mcp_servers,
            client_name: cfg.client_name,
            client_version: cfg.client_version,
            request_timeout: cfg.request_timeout,
            cancel_timeout: cfg.cancel_timeout,
            permission_policy: cfg.permission_policy,
        }
    }
}

#[derive(Clone)]
pub struct TransportConfig {
    pub mcp_servers: Vec<Value>,
    pub client_name: String,
    pub client_version: String,
    pub request_timeout: Duration,
    pub cancel_timeout: Duration,
    pub permission_policy: PermissionPolicy,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            mcp_servers: Vec::new(),
            client_name: "ion".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            request_timeout: Duration::from_secs(30),
            cancel_timeout: Duration::from_secs(5),
            permission_policy: PermissionPolicy::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub enum PermissionPolicy {
    #[default]
    Cancel,
    Reject,
    AllowOnce,
    AllowAlways,
    /// Only active prompts reach the host. A full or closed channel cancels the request.
    Review(mpsc::Sender<PermissionRequest>),
}

/// A client running on the current Tokio runtime. Call [`Self::close`] to join
/// shutdown; dropping the client only initiates it.
pub struct AcpClient {
    cfg: TransportConfig,
    shared: Arc<Shared>,
    tx: mpsc::Sender<Vec<u8>>,
    task: JoinHandle<Result<(), ProtoError>>,
}

impl AcpClient {
    /// New session IDs are peer-assigned; sending rechecks the actual envelope.
    pub fn validate_prompt(
        session_id: Option<&str>,
        prompt: &[PromptBlock],
    ) -> Result<(), ProtoError> {
        let params = PromptParams {
            session_id: session_id.unwrap_or_default(),
            prompt,
        };
        encode(
            &Request {
                jsonrpc: "2.0",
                id: 1,
                method: "session/prompt",
                params: &params,
            },
            MAX_LINE_BYTES,
        )?;
        Ok(())
    }

    pub fn spawn(cfg: ClientConfig) -> Result<Self, ProtoError> {
        let (reader, writer, peer, cfg) = peer::spawn(cfg)?;
        Ok(Self::start(reader, writer, cfg, Some(peer)))
    }

    pub fn connect<R, W>(reader: R, writer: W, cfg: TransportConfig) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::start(reader, writer, cfg, None)
    }

    fn start(
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
        mut cfg: TransportConfig,
        peer: Option<peer::Peer>,
    ) -> Self {
        let secrets = peer.as_ref().map_or_else(
            || peer::diagnostics::Secrets::with_servers(Vec::new(), &cfg.mcp_servers),
            |p| p.secrets.clone(),
        );
        let shared = Arc::new(Shared::new(secrets));
        let (tx, rx) = mpsc::channel(QUEUE);
        let task = tokio::spawn(transport::run(
            reader,
            writer,
            rx,
            tx.clone(),
            shared.clone(),
            std::mem::take(&mut cfg.permission_policy),
            peer,
        ));
        Self {
            cfg,
            shared,
            tx,
            task,
        }
    }

    pub async fn initialize(&self) -> Result<AgentInfo, ProtoError> {
        let res = self.control("initialize", json!({
            "protocolVersion": 1,
            "clientInfo": {"name": self.cfg.client_name, "version": self.cfg.client_version},
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false}
        })).await?;
        wire::agent_info(res)
    }

    pub async fn authenticate(&self, method_id: &str) -> Result<(), ProtoError> {
        self.control("authenticate", json!({"methodId":method_id}))
            .await?;
        Ok(())
    }

    pub async fn new_session(&self, cwd: &Path) -> Result<PeerSession, ProtoError> {
        let res = self
            .control(
                "session/new",
                json!({"cwd":wire::path(cwd)?,"mcpServers":self.cfg.mcp_servers}),
            )
            .await?;
        PeerSession::open(wire::required(&res, "sessionId")?, res)
    }

    /// Delivers this session's replay in wire order before returning.
    pub async fn load_session(
        &self,
        session_id: &str,
        cwd: &Path,
        on_update: impl FnMut(SessionUpdate),
    ) -> Result<PeerSession, ProtoError> {
        let method = "session/load";
        let params = json!({"sessionId": session_id, "cwd":wire::path(cwd)?, "mcpServers": self.cfg.mcp_servers});
        let res = timeout(self.cfg.request_timeout, async {
            self.call(method, &params, Some((session_id, false)))
                .await?
                .wait(on_update)
                .await
        })
        .await
        .map_err(|_| ProtoError::Timeout(method))??;
        PeerSession::open(session_id.to_owned(), res)
    }

    /// Waits for the peer to settle the turn. Use `cancel` instead of dropping
    /// this future: abandoning an unsettled prompt or load closes the connection
    /// because later updates cannot be attributed to a specific request.
    pub async fn prompt(
        &self,
        session_id: &str,
        blocks: Vec<PromptBlock>,
        cancel: CancellationToken,
        mut on_update: impl FnMut(SessionUpdate),
    ) -> Result<PromptOutcome, ProtoError> {
        self.prompt_async(session_id, blocks, cancel, |update| {
            on_update(update);
            std::future::ready(())
        })
        .await
    }

    pub(super) async fn prompt_async<F: Future<Output = ()>>(
        &self,
        session_id: &str,
        blocks: Vec<PromptBlock>,
        cancel: CancellationToken,
        on_update: impl FnMut(SessionUpdate) -> F,
    ) -> Result<PromptOutcome, ProtoError> {
        let params = PromptParams {
            session_id,
            prompt: &blocks,
        };
        let mut call = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(PromptOutcome { stop_reason: "cancelled".into() }),
            call = self.call("session/prompt", &params, Some((session_id, true))) => call?,
        };
        let call_id = call.id;
        let res = call.wait_async(on_update);
        tokio::pin!(res);
        let res = tokio::select! {
            biased;
            out = &mut res => out?,
            () = cancel.cancelled() => {
                timeout(self.cfg.cancel_timeout, async {
                    {
                        let _gate = self.shared.send_gate.lock().await;
                        if self.shared.begin_cancel(session_id, call_id) {
                            self.send(&json!({
                                "jsonrpc":"2.0", "method":"session/cancel",
                                "params":{"sessionId":session_id}
                            })).await?;
                        }
                    }
                    res.await
                }).await.map_err(|_| ProtoError::Timeout("session/cancel"))??
            }
        };
        Ok(PromptOutcome {
            stop_reason: wire::required(&res, "stopReason")?,
        })
    }

    pub async fn close(mut self) -> Result<(), ProtoError> {
        self.shared.stop.cancel();
        (&mut self.task).await.map_err(std::io::Error::other)?
    }

    async fn control(&self, method: &'static str, params: Value) -> Result<Value, ProtoError> {
        timeout(self.cfg.request_timeout, async {
            self.call(method, &params, None).await?.wait(|_| {}).await
        })
        .await
        .map_err(|_| ProtoError::Timeout(method))?
    }

    async fn call(
        &self,
        method: &'static str,
        params: &impl serde::Serialize,
        session: Option<(&str, bool)>,
    ) -> Result<Call<'_>, ProtoError> {
        let mut call = self.shared.register(session)?;
        self.send(&Request {
            jsonrpc: "2.0",
            id: call.id,
            method,
            params,
        })
        .await?;
        call.sent = true;
        Ok(call)
    }

    async fn send(&self, msg: &impl serde::Serialize) -> Result<(), ProtoError> {
        if self.tx.send(encode(msg, MAX_LINE_BYTES)?).await.is_err() {
            self.shared.done.cancelled().await;
            return Err(self.shared.error());
        }
        Ok(())
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        self.shared.stop.cancel();
    }
}

#[derive(serde::Serialize)]
struct Request<'a, T> {
    jsonrpc: &'static str,
    id: u64,
    method: &'static str,
    params: &'a T,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PromptParams<'a> {
    session_id: &'a str,
    prompt: &'a [PromptBlock],
}
