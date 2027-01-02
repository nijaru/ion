use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use super::{
    PermissionPolicy, SessionUpdate,
    peer::{self, Peer, diagnostics::Secrets},
    wire,
};
use crate::{
    ProtoError,
    framing::{MAX_LINE_BYTES, OUTPUT_TIMEOUT, QUEUE, encode, pump, read_peer_line},
};

#[derive(Clone)]
enum Failure {
    Disconnected(String),
    Protocol(&'static str),
    FrameTooLarge,
    Backpressure,
}

impl From<Failure> for ProtoError {
    fn from(err: Failure) -> Self {
        match err {
            Failure::Disconnected(msg) => Self::Disconnected(msg),
            Failure::Protocol(msg) => Self::Protocol(msg.into()),
            Failure::FrameTooLarge => Self::FrameTooLarge,
            Failure::Backpressure => Self::Backpressure,
        }
    }
}

type Reply = Result<Value, ProtoError>;

struct Pending {
    reply: oneshot::Sender<Reply>,
    updates: Option<mpsc::Sender<SessionUpdate>>,
    // Only an active prompt owns a permission lifetime.
    review: Option<CancellationToken>,
}

#[derive(Default)]
struct Registry {
    next: u64,
    calls: HashMap<u64, Pending>,
    sessions: HashMap<String, u64>,
    failure: Option<Failure>,
}

pub(super) struct Shared {
    registry: Mutex<Registry>,
    pub(super) send_gate: tokio::sync::Mutex<()>,
    pub(super) stop: CancellationToken,
    pub(super) done: CancellationToken,
    secrets: Secrets,
}

impl Shared {
    pub(super) fn new(secrets: Secrets) -> Self {
        Self {
            registry: Mutex::default(),
            send_gate: tokio::sync::Mutex::new(()),
            stop: CancellationToken::new(),
            done: CancellationToken::new(),
            secrets,
        }
    }

    // Reserving an ID for encoding must not activate updates or permissions.
    pub(super) fn reserve_id(&self) -> Result<u64, ProtoError> {
        let mut reg = self.available()?;
        let id = reg.next;
        reg.next = id
            .checked_add(1)
            .ok_or(ProtoError::InvalidRequest("ACP request IDs exhausted"))?;
        Ok(id)
    }

    fn available(&self) -> Result<std::sync::MutexGuard<'_, Registry>, ProtoError> {
        let reg = self.lock();
        if let Some(err) = &reg.failure {
            return Err(err.clone().into());
        }
        if self.stop.is_cancelled() {
            return Err(ProtoError::Disconnected("connection is closing".into()));
        }
        Ok(reg)
    }

    pub(super) fn register(
        &self,
        id: u64,
        session: Option<(&str, Option<CancellationToken>)>,
    ) -> Result<Call<'_>, ProtoError> {
        let mut reg = self.available()?;
        if let Some((id, _)) = &session
            && reg.sessions.contains_key(*id)
        {
            return Err(ProtoError::InvalidRequest(
                "another load or prompt is active for this ACP session",
            ));
        }
        let (tx, reply) = oneshot::channel();
        let (updates, rx, slot, review) = match session {
            Some((session, review)) => {
                let (tx, rx) = mpsc::channel(QUEUE);
                reg.sessions.insert(session.to_owned(), id);
                (Some(tx), Some(rx), Some(session.to_owned()), review)
            }
            None => (None, None, None, None),
        };
        reg.calls.insert(
            id,
            Pending {
                reply: tx,
                updates,
                review,
            },
        );
        Ok(Call {
            shared: self,
            id,
            sent: false,
            session: slot,
            reply,
            updates: rx,
        })
    }

    pub(super) fn begin_cancel(&self, session: &str, call_id: u64) -> bool {
        let mut reg = self.lock();
        if reg.sessions.get(session) == Some(&call_id)
            && let Some(token) = reg.calls.get_mut(&call_id).and_then(|p| p.review.take())
        {
            token.cancel();
            return true;
        }
        false
    }

    pub(super) fn error(&self) -> ProtoError {
        self.lock().failure.clone().map_or_else(
            || ProtoError::Disconnected("connection is closing".into()),
            Into::into,
        )
    }

    pub(super) fn is_closed(&self) -> bool {
        self.done.is_cancelled() || self.lock().failure.is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn finish(&self, err: Failure) {
        let mut reg = self.lock();
        if reg.failure.is_none() {
            reg.failure = Some(err);
            for (_, call) in reg.calls.drain() {
                if let Some(token) = call.review {
                    token.cancel();
                }
            }
            reg.sessions.clear();
            self.done.cancel();
        }
    }
}

struct Finished<'a>(&'a Shared);

impl Drop for Finished<'_> {
    fn drop(&mut self) {
        if !self.0.done.is_cancelled() {
            self.0
                .finish(Failure::Disconnected("transport task stopped".into()));
        }
    }
}

pub(super) struct Call<'a> {
    shared: &'a Shared,
    pub(super) id: u64,
    pub(super) sent: bool,
    session: Option<String>,
    reply: oneshot::Receiver<Reply>,
    pub(super) updates: Option<mpsc::Receiver<SessionUpdate>>,
}

impl Call<'_> {
    pub(super) async fn wait(&mut self, mut on_update: impl FnMut(SessionUpdate)) -> Reply {
        if let Some(mut rx) = self.updates.take() {
            while let Some(update) = rx.recv().await {
                on_update(update);
            }
        }
        self.reply().await
    }

    pub(super) async fn reply(&mut self) -> Reply {
        (&mut self.reply).await.map_err(|_| self.shared.error())?
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let mut reg = self.shared.lock();
        let unsettled = reg.calls.remove(&self.id);
        if let Some(session) = self.session.take() {
            if reg.sessions.get(&session) == Some(&self.id) {
                reg.sessions.remove(&session);
            }
            if let Some(call) = unsettled
                && self.sent
            {
                if let Some(token) = call.review {
                    token.cancel();
                }
                // Updates have no request ID: a late update could otherwise reach the next prompt.
                self.shared.stop.cancel();
            }
        }
    }
}

pub(super) async fn run(
    reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<Vec<u8>>,
    shared: Arc<Shared>,
    policy: PermissionPolicy,
    mut peer: Option<Peer>,
) -> Result<(), ProtoError> {
    let _finished = Finished(&shared);
    let end = {
        let input = read(reader, &tx, &shared, policy);
        let output = pump(&mut writer, rx);
        tokio::pin!(input, output);
        let deadline = sleep(Duration::ZERO);
        tokio::pin!(deadline);
        let mut exited = false;
        loop {
            tokio::select! {
                () = shared.stop.cancelled() => break None,
                err = &mut input => break Some(err),
                out = &mut output => break Some(match out {
                    Err(ProtoError::Backpressure) => Failure::Backpressure,
                    _ => Failure::Disconnected("could not write to peer".into()),
                }),
                () = async { if let Some(p) = &mut peer { p.wait_exit().await } }, if peer.is_some() && !exited => {
                    // Preserve replies already in the pipe without waiting indefinitely for inherited stdout.
                    exited = true;
                    deadline.as_mut().reset(tokio::time::Instant::now() + peer::GRACE);
                }
                () = &mut deadline, if exited => break Some(Failure::Disconnected("peer exited".into())),
            }
        }
    };
    // Revoke permissions and tool admission before waiting for a child to
    // exit or draining its diagnostics. Keep the replies for the final error.
    for call in shared.lock().calls.values_mut() {
        if let Some(token) = call.review.take() {
            token.cancel();
        }
    }
    if end.is_none() {
        let _ = timeout(peer::GRACE, writer.shutdown()).await;
    }
    drop(writer);
    let report = match peer {
        Some(peer) => Some(peer.finish().await),
        None => None,
    };
    let failure = match end {
        Some(Failure::Disconnected(msg)) => Failure::Disconnected(report.as_ref().map_or_else(
            || msg.clone(),
            |report| report.describe(&msg, &shared.secrets),
        )),
        Some(err) => err,
        None => Failure::Disconnected("client closed the connection".into()),
    };
    shared.finish(failure);
    match report {
        Some(rep) => rep.cleanup_result(),
        None => Ok(()),
    }
}

struct Decision {
    id: Value,
    lifetime: CancellationToken,
    selected: Option<String>,
}

type Reviews = FuturesUnordered<BoxFuture<'static, Decision>>;

async fn respond(tx: &mpsc::Sender<Vec<u8>>, reply: Value) -> Result<(), Failure> {
    let buf = encode(&reply, MAX_LINE_BYTES).map_err(|_| Failure::FrameTooLarge)?;
    reserve(tx).await?.send(buf);
    Ok(())
}

async fn reserve(tx: &mpsc::Sender<Vec<u8>>) -> Result<mpsc::Permit<'_, Vec<u8>>, Failure> {
    timeout(OUTPUT_TIMEOUT, tx.reserve())
        .await
        .map_err(|_| Failure::Backpressure)?
        .map_err(|_| Failure::Disconnected("writer closed".into()))
}

impl Decision {
    async fn send(self, tx: &mpsc::Sender<Vec<u8>>) -> Result<(), Failure> {
        let outcome = self
            .selected
            .as_deref()
            .map_or_else(wire::cancelled, wire::selected);
        let frame = |result: Value| {
            encode(
                &json!({"jsonrpc":"2.0", "id":self.id, "result":result}),
                MAX_LINE_BYTES,
            )
            .map_err(|_| Failure::FrameTooLarge)
        };
        let buf = frame(outcome)?;
        let slot = reserve(tx).await?;
        // Local cancellation need not wait for the send gate or writer capacity.
        slot.send(if self.lifetime.is_cancelled() {
            frame(wire::cancelled())?
        } else {
            buf
        });
        Ok(())
    }
}

#[tokio::test]
async fn cancellation_while_waiting_for_writer_capacity_revokes_selection() {
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(Vec::new()).unwrap();
    let lifetime = CancellationToken::new();
    let decision = Decision {
        id: json!(1),
        lifetime: lifetime.clone(),
        selected: Some("ok".into()),
    };
    let mut send = Box::pin(decision.send(&tx));
    assert!(futures_util::poll!(&mut send).is_pending());
    lifetime.cancel();
    rx.recv().await.unwrap();
    assert!(send.await.is_ok());
    let reply: Value = serde_json::from_slice(&rx.recv().await.unwrap()).unwrap();
    assert_eq!(reply["result"], wire::cancelled());
}

async fn read(
    reader: impl AsyncRead + Unpin,
    tx: &mpsc::Sender<Vec<u8>>,
    shared: &Shared,
    policy: PermissionPolicy,
) -> Failure {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    let mut reviews = Reviews::new();
    loop {
        // Keep the same read alive across decisions: dropping it loses partial frames.
        let line = {
            let next = read_peer_line(&mut reader, &mut buf);
            tokio::pin!(next);
            loop {
                tokio::select! {
                    line = &mut next => break line,
                    Some(decision) = reviews.next(), if !reviews.is_empty() => {
                        let _gate = shared.send_gate.lock().await;
                        if let Err(err) = decision.send(tx).await {
                            return err;
                        }
                    }
                }
            }
        };
        match line {
            Ok(Some(_)) => {}
            Ok(None) => return Failure::Disconnected("stdout closed".into()),
            Err(err) if err.kind() == io::ErrorKind::InvalidData => return Failure::FrameTooLarge,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Failure::Disconnected("peer closed stdout mid-frame".into());
            }
            Err(_) => return Failure::Disconnected("could not read from peer".into()),
        }
        let msg = serde_json::from_slice::<Value>(&buf);
        if crate::acp::wire::invalid_request_id(&buf, &msg) {
            let reply = json!({"jsonrpc":"2.0", "id":null, "error":{"code":-32600,"message":"invalid request ID"}});
            if let Err(err) = respond(tx, reply).await {
                return err;
            }
            continue;
        }
        let Ok(msg) = msg else {
            return Failure::Protocol("invalid JSON from peer");
        };
        if let Err(err) = dispatch(msg, tx, shared, &policy, &mut reviews).await {
            return err;
        }
    }
}

// Never wait for host input on the reader or while holding the send gate.
async fn permission(
    tx: &mpsc::Sender<Vec<u8>>,
    id: &Value,
    params: &Value,
    shared: &Shared,
    policy: &PermissionPolicy,
    reviews: &mut Reviews,
) -> Result<(), Failure> {
    let (req, rx) = match wire::permission_request(params) {
        Ok(pair) => pair,
        Err(msg) => {
            return respond(
                tx,
                json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32602,"message":msg}}),
            )
            .await;
        }
    };
    let active = {
        let reg = shared.lock();
        reg.sessions
            .get(&req.session_id)
            .and_then(|id| reg.calls.get(id))
            .and_then(|call| call.review.clone())
    };
    let Some(lifetime) = active.filter(|token| !token.is_cancelled()) else {
        return respond(
            tx,
            json!({"jsonrpc":"2.0", "id":id, "result":wire::cancelled()}),
        )
        .await;
    };
    let id = id.clone();
    let selected = match policy {
        PermissionPolicy::Review(host) => {
            if reviews.len() < QUEUE && host.try_send(req).is_ok() {
                reviews.push(Box::pin(async move {
                    let selected = tokio::select! {
                        () = lifetime.cancelled() => None,
                        reply = rx => reply.ok(),
                    };
                    Decision {
                        id,
                        lifetime,
                        selected,
                    }
                }));
                return Ok(());
            }
            None
        }
        _ => req.choose(policy),
    };
    Decision {
        id,
        lifetime,
        selected,
    }
    .send(tx)
    .await
}

async fn dispatch(
    mut msg: Value,
    tx: &mpsc::Sender<Vec<u8>>,
    shared: &Shared,
    policy: &PermissionPolicy,
    reviews: &mut Reviews,
) -> Result<(), Failure> {
    if msg["jsonrpc"] != "2.0" {
        return Err(Failure::Protocol("expected a JSON-RPC 2.0 message"));
    }
    if let Some(method) = msg.get("method") {
        let method = method
            .as_str()
            .ok_or(Failure::Protocol("invalid JSON-RPC method"))?;
        if let Some(id) = msg.get("id") {
            if !id.is_string() && !id.is_number() && !id.is_null() {
                return Err(Failure::Protocol("invalid peer request ID"));
            }
            if method == "session/request_permission" {
                let _gate = shared.send_gate.lock().await;
                permission(tx, id, &msg["params"], shared, policy, reviews).await?;
            } else {
                let reply = json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Method not found"}});
                respond(tx, reply).await?;
            }
        } else if method == "session/update"
            && let Some(id) = msg["params"]["sessionId"].as_str()
        {
            let tx = {
                let reg = shared.lock();
                reg.sessions
                    .get(id)
                    .and_then(|id| reg.calls.get(id))
                    .and_then(|p| p.updates.clone())
            };
            if let Some(tx) = tx {
                let raw = msg["params"]["update"].take();
                let _ = timeout(OUTPUT_TIMEOUT, tx.send(wire::update(raw)))
                    .await
                    .map_err(|_| Failure::Backpressure)?;
            }
        }
        return Ok(());
    }
    let obj = msg
        .as_object_mut()
        .ok_or(Failure::Protocol("expected JSON-RPC object"))?;
    let id = obj
        .get("id")
        .ok_or(Failure::Protocol("response has no ID"))?;
    if !id.is_string() && !id.is_number() && !id.is_null() {
        return Err(Failure::Protocol("invalid response ID"));
    }
    let id = id.as_u64();
    let reply = match (obj.remove("result"), obj.remove("error")) {
        (Some(out), None) => Ok(out),
        (None, Some(err)) => {
            let code = err["code"].as_i64().and_then(|n| i32::try_from(n).ok());
            let (Some(code), Some(msg)) = (code, err["message"].as_str()) else {
                return Err(Failure::Protocol("invalid JSON-RPC error"));
            };
            Err(ProtoError::Remote {
                code,
                message: shared.secrets.diagnostic(msg, 1024),
            })
        }
        _ => {
            return Err(Failure::Protocol(
                "response must have either result or error",
            ));
        }
    };
    if let Some(id) = id
        && let Some(call) = shared.lock().calls.remove(&id)
    {
        if let Some(token) = call.review {
            token.cancel();
        }
        let _ = call.reply.send(reply);
    }
    Ok(())
}
