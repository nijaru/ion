#![cfg(test)]
#![allow(clippy::unwrap_used)]

#[path = "proto/acp.rs"]
mod acp_cases;
#[path = "proto/acp_client.rs"]
mod acp_client;
#[path = "proto/rpc.rs"]
mod rpc_cases;
#[path = "proto/rpc_regressions.rs"]
mod rpc_regressions;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ion_agent::{
    ContentPart, ModelId, ModelProvider, ModelRef, ProviderId, Runtime, ScriptedProvider, Session,
    StreamFuture, ToolSpec,
};
use ion_ai::{Message, Request, Response, Role, StopReason};
use ion_proto::framing::{MAX_LINE_BYTES, read_line_lf, write_json_line};
use ion_session::{Event, Journal, SqliteJournal, TurnMachine, WallMs};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf, duplex, split},
    sync::Semaphore,
    task::JoinHandle,
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(15);

struct Client {
    rx: BufReader<ReadHalf<DuplexStream>>,
    tx: WriteHalf<DuplexStream>,
    buf: Vec<u8>,
}

impl Client {
    fn connect(
        cap: usize,
    ) -> (
        Self,
        BufReader<ReadHalf<DuplexStream>>,
        WriteHalf<DuplexStream>,
    ) {
        let (client, server) = duplex(cap);
        let (rx, tx) = split(client);
        let (input, output) = split(server);
        (
            Self {
                rx: BufReader::new(rx),
                tx,
                buf: Vec::new(),
            },
            BufReader::new(input),
            output,
        )
    }

    async fn send(&mut self, req: Value) {
        timeout(DEADLINE, write_json_line(&mut self.tx, &req))
            .await
            .unwrap()
            .unwrap();
    }

    async fn recv(&mut self) -> (Value, usize) {
        recv(&mut self.rx, &mut self.buf).await
    }

    async fn find(&mut self, pred: impl Fn(&Value) -> bool) -> (Value, usize) {
        loop {
            let (msg, n) = self.recv().await;
            if pred(&msg) {
                return (msg, n);
            }
        }
    }

    async fn reply(&mut self, id: &str) -> Value {
        self.find(|msg| msg["id"] == id).await.0
    }

    async fn eof(&mut self) {
        self.tx.shutdown().await.unwrap();
    }
}

async fn recv(rx: &mut BufReader<ReadHalf<DuplexStream>>, buf: &mut Vec<u8>) -> (Value, usize) {
    try_recv(rx, buf).await.unwrap()
}

async fn try_recv(
    rx: &mut BufReader<ReadHalf<DuplexStream>>,
    buf: &mut Vec<u8>,
) -> std::io::Result<(Value, usize)> {
    let n = timeout(DEADLINE, read_line_lf(rx, buf, MAX_LINE_BYTES))
        .await??
        .ok_or(std::io::ErrorKind::UnexpectedEof)?;
    Ok((serde_json::from_slice(buf)?, n + 1))
}

fn rpc(session: Session, cap: usize) -> (Client, JoinHandle<Result<(), ion_proto::ProtoError>>) {
    let (client, rx, tx) = Client::connect(cap);
    (client, tokio::spawn(ion_proto::rpc::serve(session, rx, tx)))
}

async fn joined(task: JoinHandle<Result<(), ion_proto::ProtoError>>) {
    timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();
}

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ion-proto-{}-{now}-{n}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Gated {
    start: Arc<Semaphore>,
    go: Arc<Semaphore>,
    script: ScriptedProvider,
}

impl ModelProvider for Gated {
    fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
        Box::pin(async move {
            self.start.add_permits(1);
            self.go.acquire().await.unwrap().forget();
            self.script.stream(req).await
        })
    }
}

fn gated(responses: Vec<Response>) -> (Gated, Arc<Semaphore>, Arc<Semaphore>) {
    let start = Arc::new(Semaphore::new(0));
    let go = Arc::new(Semaphore::new(0));
    let provider = Gated {
        start: start.clone(),
        go: go.clone(),
        script: ScriptedProvider::new(responses),
    };
    (provider, start, go)
}

async fn started(start: &Semaphore) {
    timeout(DEADLINE, start.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
}

fn model() -> ModelRef {
    ModelRef {
        provider: ProviderId("test".into()),
        model: ModelId("test".into()),
    }
}

fn say(s: &str) -> Response {
    response(StopReason::EndTurn, vec![ContentPart::Text(s.into())])
}

fn call(id: &str) -> ContentPart {
    ContentPart::ToolCall {
        id: id.into(),
        name: "unit".into(),
        args: json!({}),
        replay: None,
    }
}

fn response(stop: StopReason, parts: Vec<ContentPart>) -> Response {
    Response {
        parts,
        stop,
        usage: None,
        response_id: None,
    }
}

fn failing_cleanup() -> (Runtime, Arc<Semaphore>) {
    use ion_agent::{ToolError, fn_tool};

    let start = Arc::new(Semaphore::new(0));
    let tool = fn_tool(spec(), {
        let start = start.clone();
        move |_: Value, ctx| {
            let start = start.clone();
            async move {
                start.add_permits(1);
                ctx.cancel.cancelled().await;
                Err(ToolError::Cleanup("cleanup failed in fixture".into()))
            }
        }
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([response(StopReason::ToolUse, vec![call("cancel")])]),
        model(),
    )
    .tools(vec![Arc::new(tool)])
    .build()
    .unwrap();
    (rt, start)
}

fn spec() -> ToolSpec {
    ToolSpec {
        name: "unit".into(),
        description: "test fixture".into(),
        schema: json!({"type":"object"}),
    }
}

fn suspend(rt: &Runtime, db: &mut SqliteJournal) -> (u64, u64) {
    let head = db.head().unwrap();
    let plan = TurnMachine::step(
        &head,
        None,
        Event::Submit {
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("unfinished".into())],
            },
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap()
    .into_plan()
    .unwrap();
    db.commit(plan).unwrap();

    let head = db.head().unwrap();
    let active = head.active.as_ref().unwrap();
    let plan = TurnMachine::step(
        &head,
        None,
        Event::ModelDone {
            turn: active.turn,
            attempt: active.in_flight_attempt.unwrap(),
            resp: response(StopReason::ToolUse, vec![call("pending")]),
            rejected: Vec::new(),
            wall_ms: WallMs(2),
        },
    )
    .unwrap()
    .into_plan()
    .unwrap();
    db.commit(plan).unwrap();
    (active.turn.0, active.generation)
}
