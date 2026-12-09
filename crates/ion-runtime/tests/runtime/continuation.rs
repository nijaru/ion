use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use ion_runtime::*;
use ion_wire::{ReplayScope, prefix_hash};
use serde_json::Value;

use super::{model, say};

fn said(s: &str, id: &str) -> Response {
    Response {
        response_id: Some(id.into()),
        ..say(s)
    }
}

struct Scoped {
    inner: Arc<ScriptedProvider>,
    scope: Mutex<ReplayScope>,
}

impl Scoped {
    fn requests(&self) -> Vec<Request> {
        self.inner.requests()
    }
}

impl ModelProvider for Scoped {
    fn stream(&self, req: Request) -> StreamFuture<'_> {
        self.inner.stream(req)
    }

    fn wire_format(&self) -> Option<WireFormat> {
        Some(WireFormat::Responses)
    }

    fn replay_scope(&self) -> Option<ReplayScope> {
        Some(*self.scope.lock().unwrap())
    }
}

#[tokio::test]
async fn second_turn_carries_previous_response_id_and_verified_prefix() {
    let scope = ReplayScope::new("loopback-a", None);
    let p = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::new([
            said("first", "resp_1"),
            said("second", "resp_2"),
        ])),
        scope: Mutex::new(scope),
    });
    let rt = Runtime::builder(p.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("one").await.unwrap();
    s.prompt("two").await.unwrap();
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].continuation, None);
    let c = reqs[1]
        .continuation
        .as_ref()
        .expect("continuation attached");
    assert_eq!(c.response_id, "resp_1");
    assert_eq!(c.scope, Some(scope));
    assert!(c.stateful);
    assert_eq!(c.prefix_len, reqs[0].messages.len());
    assert_eq!(c.prefix_hash, prefix_hash(&reqs[0]));
    assert_eq!(reqs[1].messages[..c.prefix_len], reqs[0].messages[..]);
    s.close().await.unwrap();
}

#[tokio::test]
async fn compaction_drops_continuation_and_sends_a_full_projection() {
    let scope = ReplayScope::new("loopback-b", None);
    let summarizer = Arc::new(ScriptedProvider::new([say("summary of settled work")]));
    let p = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::new([
            said("first", "resp_1"),
            said("after", "resp_2"),
        ])),
        scope: Mutex::new(scope),
    });
    let rt = Runtime::builder(p.clone(), model())
        .context(ContextConfig {
            max_input_bytes: 8192,
            reply_reserve_bytes: 64,
            keep_recent_turns: 0,
        })
        .compaction(CompactionPolicy {
            summarizer: Some((summarizer, model())),
            ..CompactionPolicy::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("one").await.unwrap();
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    let out = s.prompt("two").await.unwrap();
    assert_eq!(out.outcome, TurnOutcome::Completed);
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].continuation, None);
    assert_eq!(reqs[1].continuation, None);
    s.close().await.unwrap();
}

#[tokio::test]
async fn scope_and_model_switches_drop_continuation() {
    let scope = ReplayScope::new("loopback-c", None);
    let p = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::new([
            said("first", "resp_1"),
            said("second", "resp_2"),
            said("third", "resp_3"),
        ])),
        scope: Mutex::new(scope),
    });
    let rt = Runtime::builder(p.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("one").await.unwrap();
    *p.scope.lock().unwrap() = ReplayScope::new("loopback-c2", None);
    s.prompt("two").await.unwrap();
    let mut other = model();
    other.model.0 = "other".into();
    s.set_model(p.clone(), other, None, None, None)
        .await
        .unwrap();
    *p.scope.lock().unwrap() = scope;
    s.prompt("three").await.unwrap();
    let reqs = p.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].continuation, None);
    assert_eq!(reqs[1].continuation, None);
    assert_eq!(reqs[2].continuation, None);
    s.close().await.unwrap();
}

#[tokio::test]
async fn stale_previous_response_id_retries_with_full_body_exactly_once() {
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    const MISSING: &str = r#"{"error":{"code":"previous_response_not_found","message":"expired"}}"#;
    let sock = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let ep = Endpoint {
        wire: WireFormat::Responses,
        base_url: format!("http://{addr}").parse().unwrap(),
        api_key: None,
        headers: vec![],
        chat_token_field: None,
    };
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let server = tokio::spawn({
        let seen = seen.clone();
        async move {
            let mut n = 0;
            loop {
                let (conn, _) = sock.accept().await.unwrap();
                let mut rx = BufReader::new(conn);
                let mut line = String::new();
                let mut len = 0;
                loop {
                    line.clear();
                    if rx.read_line(&mut line).await.unwrap() == 0 {
                        break;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut buf = vec![0; len];
                rx.read_exact(&mut buf).await.unwrap();
                let prev = serde_json::from_slice::<Value>(&buf).ok().and_then(|b| {
                    b.get("previous_response_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
                seen.lock().unwrap().push(prev.clone());
                let reply = match prev {
                    Some(_) => format!(
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{MISSING}",
                        MISSING.len()
                    ),
                    None => {
                        n += 1;
                        let data = format!(
                            "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_{n}\",\"output\":[]}}}}\n\n"
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
                            data.len()
                        )
                    }
                };
                rx.get_mut().write_all(reply.as_bytes()).await.unwrap();
                rx.get_mut().shutdown().await.unwrap();
            }
        }
    });
    let rt = Runtime::builder(HttpProvider::new(ep).unwrap(), model())
        .retry(RetryPolicy {
            initial_delay: Duration::ZERO,
            ..RetryPolicy::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("one").await.unwrap();
    let out = s.prompt("two").await.unwrap();
    assert_eq!(out.outcome, TurnOutcome::Completed);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0], None);
    assert_eq!(seen[1].as_deref(), Some("resp_1"));
    assert_eq!(seen[2], None);
    s.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn hint_note_is_part_of_the_recorded_prefix() {
    // The ephemeral [ctx] hint is appended to the wire request after
    // projection. If the anchor undercounts it, the next turn would attach
    // continuation against a prefix the provider never saw in that shape.
    let scope = ReplayScope::new("loopback-hints", None);
    let mut r1 = said("first", "resp_1");
    r1.usage = Some(Usage {
        input: 64_000,
        ..Usage::default()
    });
    let mut r2 = said("second", "resp_2");
    r2.usage = Some(Usage {
        input: 65_000,
        ..Usage::default()
    });
    let p = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::new([r1, r2, said("third", "resp_3")])),
        scope: Mutex::new(scope),
    });
    let rt = Runtime::builder(p.clone(), model())
        .context_window(128_000)
        .compaction_hints(true)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("one").await.unwrap();
    s.prompt("two").await.unwrap();
    s.prompt("three").await.unwrap();
    let reqs = p.requests();
    assert_eq!(reqs.len(), 3);
    // Turn 2 carried the hint as its last message (64k >= window/2).
    let last = reqs[1].messages.last().unwrap();
    assert!(
        matches!(&last.parts[..], [ContentPart::Text(t)] if t.starts_with("[ctx ")),
        "{last:?}"
    );
    // Turn 3's hint is throttled away (delta below threshold), so its prefix
    // diverges from the recorded one at the note slot: no continuation.
    assert_eq!(reqs[2].continuation, None);
    s.close().await.unwrap();
}
