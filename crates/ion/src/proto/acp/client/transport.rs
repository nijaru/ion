use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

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
use crate::proto::{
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
}

struct SessionSlot {
    call_id: u64,
    prompt: bool,
    cancelling: bool,
}

#[derive(Default)]
struct Registry {
    next: u64,
    calls: HashMap<u64, Pending>,
    sessions: HashMap<String, SessionSlot>,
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
    pub(super) fn new(secrets: Option<Secrets>) -> Self {
        Self {
            registry: Mutex::default(),
            send_gate: tokio::sync::Mutex::new(()),
            stop: CancellationToken::new(),
            done: CancellationToken::new(),
            secrets: secrets.unwrap_or_default(),
        }
    }

    pub(super) fn register(&self, session: Option<(&str, bool)>) -> Result<Call<'_>, ProtoError> {
        let mut reg = self.lock();
        if let Some(err) = &reg.failure {
            return Err(err.clone().into());
        }
        if self.stop.is_cancelled() {
            return Err(ProtoError::Disconnected("connection is closing".into()));
        }
        if let Some((id, _)) = session
            && reg.sessions.contains_key(id)
        {
            return Err(ProtoError::InvalidRequest(
                "another load or prompt is active for this ACP session",
            ));
        }
        let id = reg.next;
        reg.next = id
            .checked_add(1)
            .ok_or(ProtoError::InvalidRequest("ACP request IDs exhausted"))?;
        let (tx, reply) = oneshot::channel();
        let (updates, rx, slot) = match session {
            Some((session, prompt)) => {
                let (tx, rx) = mpsc::channel(QUEUE);
                reg.sessions.insert(
                    session.to_owned(),
                    SessionSlot {
                        call_id: id,
                        prompt,
                        cancelling: false,
                    },
                );
                (Some(tx), Some(rx), Some(session.to_owned()))
            }
            None => (None, None, None),
        };
        reg.calls.insert(id, Pending { reply: tx, updates });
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
        if !reg.calls.contains_key(&call_id) {
            return false;
        }
        if let Some(slot) = reg.sessions.get_mut(session)
            && slot.call_id == call_id
        {
            slot.cancelling = true;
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

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn finish(&self, err: Failure) {
        let mut reg = self.lock();
        if reg.failure.is_none() {
            reg.failure = Some(err);
            reg.calls.clear();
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
    updates: Option<mpsc::Receiver<SessionUpdate>>,
}

impl Call<'_> {
    pub(super) async fn wait(&mut self, mut on_update: impl FnMut(SessionUpdate)) -> Reply {
        let reply = loop {
            tokio::select! {
                biased;
                reply = &mut self.reply => break reply,
                Some(update) = async {
                    match &mut self.updates {
                        Some(rx) => rx.recv().await,
                        None => None,
                    }
                } => on_update(update),
            }
        };
        // The dispatcher never enqueues an update for this call after publishing its reply.
        if let Some(rx) = &mut self.updates {
            while let Ok(update) = rx.try_recv() {
                on_update(update);
            }
        }
        reply.map_err(|_| self.shared.error())?
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let mut reg = self.shared.lock();
        let unsettled = reg.calls.remove(&self.id).is_some();
        if let Some(session) = self.session.take() {
            if reg
                .sessions
                .get(&session)
                .is_some_and(|slot| slot.call_id == self.id)
            {
                reg.sessions.remove(&session);
            }
            if unsettled && self.sent {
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

async fn read(
    reader: impl AsyncRead + Unpin,
    tx: &mpsc::Sender<Vec<u8>>,
    shared: &Shared,
    policy: PermissionPolicy,
) -> Failure {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        match read_peer_line(&mut reader, &mut buf).await {
            Ok(Some(_)) => {}
            Ok(None) => return Failure::Disconnected("stdout closed".into()),
            Err(err) if err.kind() == io::ErrorKind::InvalidData => return Failure::FrameTooLarge,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Failure::Disconnected("peer closed stdout mid-frame".into());
            }
            Err(_) => return Failure::Disconnected("could not read from peer".into()),
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&buf) else {
            return Failure::Protocol("invalid JSON from peer");
        };
        if let Err(err) = dispatch(msg, tx, shared, policy).await {
            return err;
        }
    }
}

async fn dispatch(
    mut msg: Value,
    tx: &mpsc::Sender<Vec<u8>>,
    shared: &Shared,
    policy: PermissionPolicy,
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
            let _gate = if method == "session/request_permission" {
                Some(shared.send_gate.lock().await)
            } else {
                None
            };
            let reply = if method == "session/request_permission" {
                match wire::permission_request(&msg["params"]) {
                    Ok(req) => {
                        let active = {
                            let reg = shared.lock();
                            reg.sessions.get(&req.session_id).is_some_and(|slot| {
                                slot.prompt
                                    && !slot.cancelling
                                    && reg.calls.contains_key(&slot.call_id)
                            })
                        };
                        let outcome = if active {
                            req.choose(policy)
                        } else {
                            wire::cancelled()
                        };
                        json!({"jsonrpc":"2.0", "id":id, "result":outcome})
                    }
                    Err(msg) => {
                        json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32602,"message":msg}})
                    }
                }
            } else {
                json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Method not found"}})
            };
            let buf = encode(&reply, MAX_LINE_BYTES).map_err(|_| Failure::FrameTooLarge)?;
            timeout(OUTPUT_TIMEOUT, tx.send(buf))
                .await
                .map_err(|_| Failure::Backpressure)?
                .map_err(|_| Failure::Disconnected("writer closed".into()))?;
            drop(_gate);
        } else if method == "session/update"
            && let Some(id) = msg["params"]["sessionId"].as_str()
        {
            let tx = {
                let reg = shared.lock();
                reg.sessions
                    .get(id)
                    .and_then(|slot| reg.calls.get(&slot.call_id))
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
        let _ = call.reply.send(reply);
    }
    Ok(())
}
