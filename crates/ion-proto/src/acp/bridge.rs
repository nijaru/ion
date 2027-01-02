//! Stateless Streamable HTTP MCP for one trusted ACP connection. Only the
//! actor executes proposals. Discovery is available during session/new/load.
mod http;
mod reports;
use super::client::SessionUpdate;
use reports::{Calls, Reports};

use ion_agent::{AgentEvent, CancellationToken, CatalogHandle};
use serde_json::{Value, json};
use std::fmt::Write;
use std::{
    io,
    net::Ipv4Addr,
    sync::{Arc, Mutex, Weak},
};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
};

pub(super) struct Bridge {
    active: watch::Sender<Weak<Turn>>,
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

struct Server {
    bearer: String,
    catalog: CatalogHandle,
}

struct Turn {
    calls: Mutex<Calls>,
    events: mpsc::Sender<AgentEvent>,
    cancel: CancellationToken,
    admission: watch::Sender<Admission>,
}

#[derive(Default)]
struct Admission {
    closed: bool,
    inflight: usize,
}

impl Turn {
    fn admit(&self) -> Option<InflightGuard<'_>> {
        self.admission
            .send_if_modified(|state| {
                if state.closed || self.cancel.is_cancelled() {
                    return false;
                }
                state.inflight += 1;
                true
            })
            .then(|| InflightGuard(&self.admission))
    }

    fn close(&self) {
        self.admission.send_modify(|state| state.closed = true);
        self.cancel.cancel();
    }
}

struct InflightGuard<'a>(&'a watch::Sender<Admission>);

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|state| state.inflight -= 1);
    }
}

impl Bridge {
    pub async fn bind(catalog: CatalogHandle) -> io::Result<(Self, Value)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let mut random = [0u8; 32];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let mut bearer = String::from("Bearer ");
        for byte in random {
            write!(bearer, "{byte:02x}").map_err(io::Error::other)?;
        }
        let descriptor = json!({
            "type":"http", "name":"ion", "url":format!("http://{}/mcp",listener.local_addr()?),
            "headers":[{"name":"Authorization","value":bearer}]
        });
        let server = Arc::new(Server { bearer, catalog });
        let (active, current) = watch::channel(Weak::new());
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let task = tokio::spawn(async move {
            let mut requests = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    _ = requests.join_next(), if !requests.is_empty() => (),
                    connection = listener.accept(), if requests.len() < 16 => {
                        let (socket, _) = connection?;
                        // A slow sender cannot borrow authority from a later turn.
                        requests.spawn(http::serve(socket, server.clone(), current.borrow().clone()));
                    }
                }
            }
            drop(listener);
            requests.shutdown().await;
            Ok(())
        });
        Ok((Self { active, stop, task }, descriptor))
    }

    pub fn activate(&self, events: mpsc::Sender<AgentEvent>, cancel: CancellationToken) -> Guard {
        let turn = Arc::new(Turn {
            events,
            cancel,
            calls: Mutex::default(),
            admission: watch::channel(Admission::default()).0,
        });
        self.active.send_replace(Arc::downgrade(&turn));
        Guard {
            turn,
            reports: Reports::default(),
            limited: false,
        }
    }

    pub async fn close(mut self) -> io::Result<()> {
        self.stop.cancel();
        (&mut self.task).await.map_err(io::Error::other)?
    }
}

#[tokio::test]
async fn close_joins_the_listener_task() -> io::Result<()> {
    let (bridge, _) = Bridge::bind(CatalogHandle::default()).await?;
    let listener = bridge.task.abort_handle();
    assert!(!listener.is_finished());
    bridge.close().await?;
    assert!(listener.is_finished());
    Ok(())
}

#[tokio::test]
async fn settlement_closes_admission_before_waiting_for_registered_calls() {
    let (bridge, _) = Bridge::bind(CatalogHandle::default()).await.unwrap();
    let guard = bridge.activate(mpsc::channel(1).0, CancellationToken::new());
    let turn = guard.turn.clone();
    let handler = turn.admit().unwrap();
    let mut settle = Box::pin(guard.unmatched());
    assert!(futures_util::poll!(&mut settle).is_pending());
    assert!(turn.admit().is_none());
    drop(handler);
    assert!(futures_util::poll!(&mut settle).is_ready());
    assert!(turn.admit().is_none());
    bridge.close().await.unwrap();
}

pub(super) struct Guard {
    turn: Arc<Turn>,
    reports: Reports,
    limited: bool,
}

impl Guard {
    pub fn report(&mut self, update: SessionUpdate) {
        if !self.limited && !self.reports.push(update) {
            self.limited = true;
            self.turn.close();
        }
    }

    pub async fn unmatched(mut self) -> (Vec<SessionUpdate>, bool) {
        // Cancel any still-running local calls and wait for admitted HTTP
        // handlers to record their outcomes before reconciling peer echoes.
        self.turn.close();
        let mut admission = self.turn.admission.subscribe();
        let _ = admission.wait_for(|state| state.inflight == 0).await;
        let calls = std::mem::take(&mut *self.turn.calls.lock().unwrap_or_else(|e| e.into_inner()));
        (self.reports.unmatched(&calls), self.limited)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.turn.close();
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

// No recursive agents, session management, third-party MCP or code wrappers.
// Use the same predicate for discovery and dispatch, including direct guesses.
fn workspace(name: &str) -> bool {
    matches!(
        name,
        "read" | "write" | "edit" | "bash" | "ls" | "find" | "grep"
    )
}

fn fault(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code,"message":message}})
}

impl Server {
    async fn rpc(&self, body: &[u8], turn: Option<Arc<Turn>>) -> Option<Value> {
        let Ok(mut req) = serde_json::from_slice::<Value>(body) else {
            return Some(fault(&Value::Null, -32700, "Parse error"));
        };
        let method = req["method"].as_str();
        if req["jsonrpc"] != "2.0" || method.is_none() {
            return Some(fault(&Value::Null, -32600, "Invalid Request"));
        }
        // Notifications (including notifications/initialized) never execute tools.
        let id = req.get("id")?;
        if !id.is_string() && !id.is_i64() && !id.is_u64() {
            return Some(fault(&Value::Null, -32600, "Invalid Request"));
        }
        let id = id.clone();
        let result = match method {
            Some("initialize") => {
                let version = req["params"]["protocolVersion"]
                    .as_str()
                    .filter(|v| matches!(*v, "2025-06-18" | "2025-11-25"))
                    .unwrap_or("2025-03-26");
                json!({"protocolVersion":version,"capabilities":{"tools":{}},
                    "serverInfo":{"name":"ion","version":env!("CARGO_PKG_VERSION")}})
            }
            Some("ping") => json!({}),
            Some("tools/list") => {
                let tools: Vec<_> = self.catalog.active().specs().filter(|s| workspace(&s.name)).map(|s| {
                    json!({"name":s.name, "description":s.description, "inputSchema":s.schema})
                }).collect();
                json!({"tools":tools})
            }
            Some("tools/call") => {
                let mut params = req.get_mut("params").map(Value::take).unwrap_or_default();
                let args = params
                    .get_mut("arguments")
                    .map(Value::take)
                    .unwrap_or_else(|| json!({}));
                let Some(name) = params["name"].as_str().filter(|_| args.is_object()) else {
                    return Some(fault(&id, -32602, "Invalid tool parameters"));
                };
                if !workspace(name) || self.catalog.active().spec(name).is_none() {
                    return Some(fault(&id, -32602, "Unknown or disabled tool"));
                }
                let Some(turn) = turn else {
                    return Some(fault(&id, -32000, "No active turn"));
                };
                let Some(_inflight) = turn.admit() else {
                    return Some(fault(&id, -32000, "No active turn"));
                };
                let input = reports::key(&args);
                let (reply, response) = oneshot::channel();
                let call = AgentEvent::Invoke {
                    tool: name.into(),
                    args,
                    cancel: turn.cancel.clone(),
                    reply,
                };
                if turn.events.send(call).await.is_err() {
                    return Some(fault(&id, -32000, "Turn closed"));
                }
                // The actor drains admitted effects independently of this socket.
                let (error, text, images) = match response.await {
                    Ok(Ok(result)) => {
                        turn.calls
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .observed(name, input, &result.facts, result.success);
                        (!result.success, result.text, result.images)
                    }
                    Ok(Err(text)) => (true, text, vec![]),
                    Err(_) => return Some(fault(&id, -32603, "Tool outcome unavailable")),
                };
                let mut content = vec![json!({"type":"text","text":text})];
                content.extend(images.iter().map(super::update::image));
                json!({"content":content,"isError":error})
            }
            _ => return Some(fault(&id, -32601, "Method not found")),
        };
        Some(json!({"jsonrpc":"2.0", "id":id, "result":result}))
    }
}
