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

pub(super) struct PreparedPrompt {
    session_id: String,
    id: u64,
    frame: Vec<u8>,
}

impl AcpClient {
    /// New session IDs are peer-assigned; sending rechecks the actual envelope.
    pub fn validate_prompt(
        session_id: Option<&str>,
        prompt: &[PromptBlock],
    ) -> Result<(), ProtoError> {
        Self::prompt_frame(1, session_id.unwrap_or_default(), prompt).map(drop)
    }

    fn prompt_frame(
        id: u64,
        session_id: &str,
        prompt: &[PromptBlock],
    ) -> Result<Vec<u8>, ProtoError> {
        encode(
            &Request {
                jsonrpc: "2.0",
                id,
                method: "session/prompt",
                params: &PromptParams { session_id, prompt },
            },
            MAX_LINE_BYTES,
        )
    }

    pub(super) fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }

    pub(super) fn prepare_prompt(
        &self,
        session_id: &str,
        blocks: &[PromptBlock],
    ) -> Result<PreparedPrompt, ProtoError> {
        let id = self.shared.reserve_id()?;
        let frame = Self::prompt_frame(id, session_id, blocks)?;
        Ok(PreparedPrompt {
            session_id: session_id.into(),
            id,
            frame,
        })
    }

    pub async fn spawn(cfg: ClientConfig) -> Result<Self, ProtoError> {
        let (reader, writer, peer, cfg) = peer::spawn(cfg).await?;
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
            self.call(method, &params, Some((session_id, None)))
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
        let prompt = self.prepare_prompt(session_id, &blocks)?;
        self.prompt_async(prompt, cancel.child_token(), |update| {
            on_update(update);
            std::future::ready(())
        })
        .await
    }

    pub(super) async fn prompt_async<F: Future<Output = ()>>(
        &self,
        prompt: PreparedPrompt,
        cancel: CancellationToken,
        mut on_update: impl FnMut(SessionUpdate) -> F,
    ) -> Result<PromptOutcome, ProtoError> {
        let session_id = prompt.session_id.as_str();
        // Wire settlement revokes local tools and reviews immediately, even
        // when delivery of earlier observations is still backpressured.
        let mut call = self
            .shared
            .register(prompt.id, Some((session_id, Some(cancel.clone()))))?;
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(PromptOutcome { stop_reason: "cancelled".into() }),
            out = self.send_frame(prompt.frame) => out?,
        }
        call.sent = true;
        let updates = call.updates.take();
        // Dispatch removes the sender at wire settlement. Local journal writes
        // can still be blocked then, and must not consume the cancel deadline.
        let drain = async {
            if let Some(mut rx) = updates {
                while let Some(update) = rx.recv().await {
                    on_update(update).await;
                }
            }
        };
        let wire = async move {
            let call_id = call.id;
            tokio::select! {
                biased;
                reply = call.reply() => reply,
                err = self.cancel_deadline(session_id, call_id, cancel) => Err(err),
            }
        };
        let (res, ()) = tokio::join!(wire, drain);
        let res = res?;
        Ok(PromptOutcome {
            stop_reason: wire::required(&res, "stopReason")?,
        })
    }

    // Keep polling the reply even while cancellation waits for the send gate.
    async fn cancel_deadline(
        &self,
        session_id: &str,
        call_id: u64,
        cancel: CancellationToken,
    ) -> ProtoError {
        cancel.cancelled().await;
        timeout(self.cfg.cancel_timeout, async {
            {
                let _gate = self.shared.send_gate.lock().await;
                if self.shared.begin_cancel(session_id, call_id)
                    && let Err(err) = self
                        .send(&json!({
                            "jsonrpc":"2.0", "method":"session/cancel",
                            "params":{"sessionId":session_id}
                        }))
                        .await
                {
                    return err;
                }
            }
            std::future::pending().await
        })
        .await
        .unwrap_or(ProtoError::Timeout("session/cancel"))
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
        session: Option<(&str, Option<CancellationToken>)>,
    ) -> Result<Call<'_>, ProtoError> {
        let mut call = self.shared.register(self.shared.reserve_id()?, session)?;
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
        self.send_frame(encode(msg, MAX_LINE_BYTES)?).await
    }

    async fn send_frame(&self, frame: Vec<u8>) -> Result<(), ProtoError> {
        if self.tx.send(frame).await.is_err() {
            self.shared.done.cancelled().await;
            return Err(self.shared.error());
        }
        Ok(())
    }
}

#[tokio::test]
async fn cancellation_deadline_ends_at_reply_even_while_observations_are_blocked() {
    use crate::framing::write_json_line;
    use tokio::io::{AsyncBufReadExt, BufReader, duplex, split};

    let (client, peer) = duplex(2048);
    let (rx, tx) = split(client);
    let deadline = Duration::from_millis(100);
    let client = AcpClient::connect(
        rx,
        tx,
        TransportConfig {
            cancel_timeout: deadline,
            ..Default::default()
        },
    );
    let cancel = CancellationToken::new();
    let release = CancellationToken::new();
    let prompt = client.prepare_prompt("s", &[]).unwrap();
    let attempt = client.prompt_async(prompt, cancel.clone(), |_| {
        cancel.cancel();
        release.cancelled()
    });
    let server = async {
        let (rx, mut tx) = split(peer);
        let mut lines = BufReader::new(rx).lines();
        let req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        write_json_line(&mut tx, &json!({"jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"s", "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"partial"}}}})).await.unwrap();
        assert!(
            lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("session/cancel")
        );
        write_json_line(
            &mut tx,
            &json!({"jsonrpc":"2.0", "id":req["id"], "result":{"stopReason":"cancelled"}}),
        )
        .await
        .unwrap();
        tokio::time::sleep(deadline * 2).await;
        release.cancel();
    };
    let (out, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(attempt, server)
    })
    .await
    .unwrap();
    assert_eq!(out.unwrap().stop_reason, "cancelled");
    client.close().await.unwrap();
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
