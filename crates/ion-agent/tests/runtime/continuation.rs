use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::stream;
use ion_agent::*;
use ion_ai::{ReplayScope, prefix_hash};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::{call, calls, input, model, say};

fn said(s: &str, id: &str) -> Response {
    Response {
        response_id: Some(id.into()),
        ..say(s)
    }
}

fn done(resp: Response) -> Result<EventStream, WireError> {
    let events = stream::iter([Ok(StreamEvent::Done(resp))]);
    Ok(Box::pin(events))
}

struct Scoped {
    inner: Arc<ScriptedProvider>,
    scope: Mutex<ReplayScope>,
}

impl Scoped {
    fn requests(&self) -> Vec<Arc<Request>> {
        self.inner.requests()
    }
}

impl ModelProvider for Scoped {
    fn store_responses(&self) -> bool {
        true
    }

    fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
        self.inner.stream(req)
    }

    fn wire_format(&self) -> Option<WireFormat> {
        Some(WireFormat::Responses)
    }

    fn replay_scope(&self) -> Option<ReplayScope> {
        Some(*self.scope.lock().unwrap())
    }

    fn supports_inline_settings(&self, model: &str) -> bool {
        model == "gpt-6.2-sol"
    }

    fn supports_tool_mask(&self, _: &str) -> bool {
        true
    }
}

#[tokio::test]
async fn filtered_replies_cannot_assign_settings_to_a_previous_route() {
    let mut target = model();
    target.model = ModelId("gpt-6.2-sol".into());
    let old = ReplayScope::new("old", None);
    let hidden = Response {
        parts: vec![ContentPart::Reasoning {
            text: "not replayable on the new route".into(),
            sig: None,
            source: Some(ion_ai::ReplaySource {
                scope: Some(old),
                model: target.clone(),
                api: Some(WireFormat::Responses),
            }),
        }],
        ..say("")
    };
    let p = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::new([
            say("public"),
            hidden,
            say("visible"),
            say("final"),
        ])),
        scope: Mutex::new(old),
    });
    let rt = Runtime::builder(p.clone(), target)
        .effort(Effort::Low)
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("filtered.db");
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("first").await.unwrap();
    *p.scope.lock().unwrap() = ReplayScope::new("new", None);
    s.prompt("second").await.unwrap();
    s.set_effort(Some(Effort::High)).await.unwrap();
    s.prompt("third").await.unwrap();
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    s.prompt("fourth").await.unwrap();
    s.close().await.unwrap();
    let reqs = p.requests();
    assert_eq!(
        reqs[2]
            .messages
            .iter()
            .filter(|m| m.role == ion_ai::Role::Assistant)
            .count(),
        1
    );
    assert!(
        reqs[2]
            .settings_history
            .as_ref()
            .unwrap()
            .efforts
            .is_empty()
    );
    assert_eq!(
        reqs[3].settings_history.as_ref().unwrap().efforts,
        [(2, Some(Effort::High))]
    );
}

#[tokio::test]
async fn responses_replay_reloads_and_effort_before_the_original_follow_up() {
    use ion_ai::codec::responses::encode_request;

    let p = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::new(
            (1..=7).map(|i| said(&format!("reply {i}"), &format!("resp_{i}"))),
        )),
        scope: Mutex::new(ReplayScope::new("settings", None)),
    });
    let mut target = model();
    target.model = ModelId("gpt-6.2-sol".into());
    let rt = Runtime::builder(p.clone(), target)
        .system(vec!["original".into()])
        .effort(Effort::Low)
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(
                Arc::new(ScriptedProvider::new([say("summary")])),
                model(),
            )),
            ..CompactionPolicy::default()
        })
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.db");
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("first").await.unwrap();
    s.set_effort(Some(Effort::Medium)).await.unwrap();
    s.set_effort(Some(Effort::High)).await.unwrap();
    s.prompt("second").await.unwrap();
    let mut next = (**rt.profile()).clone();
    next.system = vec!["reloaded".into()];
    next.effort = Some(Effort::High);
    let next = Arc::new(next);
    s.reload_profile(next.clone()).await.unwrap();
    s.prompt("third").await.unwrap();
    s.prompt("fourth").await.unwrap();
    s.close().await.unwrap();

    let s = Runtime::new((*next).clone())
        .open_existing(&path)
        .await
        .unwrap();
    s.prompt("reopened").await.unwrap();
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    s.prompt("after cut").await.unwrap();
    s.set_effort(None).await.unwrap();
    s.prompt("default").await.unwrap();
    s.close().await.unwrap();
    let reqs = p.requests();
    let bodies: Vec<_> = reqs.iter().map(|r| encode_request(r).unwrap()).collect();
    assert_eq!(bodies.len(), 7);
    for body in &bodies[..5] {
        assert!(body.get("instructions").is_none());
        assert_eq!(body["reasoning"]["effort"], "low");
    }
    assert_eq!(
        bodies[0]["input"][0],
        json!({"role":"developer","content":"original"})
    );
    assert_eq!(
        bodies[1]["input"][3],
        json!({"type":"configuration_update","reasoning":{"effort":"high"}})
    );
    assert_eq!(bodies[1]["input"][4]["role"], "user");
    assert_eq!(bodies[2]["input"][6]["role"], "developer");
    assert!(
        bodies[2]["input"][6]["content"]
            .as_str()
            .unwrap()
            .ends_with("reloaded")
    );
    assert_eq!(bodies[2]["input"][7]["role"], "user");
    for (a, b) in [(0, 1), (1, 2), (2, 4)] {
        assert!(
            bodies[b]["input"]
                .as_array()
                .unwrap()
                .starts_with(bodies[a]["input"].as_array().unwrap())
        );
    }
    assert_eq!(bodies[3]["previous_response_id"], "resp_3");
    assert_eq!(bodies[3]["input"].as_array().unwrap().len(), 1);
    assert_eq!(bodies[3]["input"][0]["role"], "user");
    assert_eq!(bodies[5]["input"][0]["content"], "reloaded");
    assert_eq!(bodies[5]["reasoning"]["effort"], "high");
    assert!(bodies[6].get("reasoning").is_none());
    for body in &bodies[5..] {
        assert!(!body["input"].to_string().contains("configuration_update"));
        assert!(!body["input"].to_string().contains("original"));
    }
}

#[tokio::test]
async fn toggling_tools_preserves_declarations_but_not_authority_or_continuation() {
    let provider = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::new([
            said("first", "resp_1"),
            said("second", "resp_2"),
            calls(vec![call("stale", "optional", json!({}))]),
            said("denied", "resp_3"),
            said("last", "resp_4"),
        ])),
        scope: Mutex::new(ReplayScope::new("native", None)),
    });
    let optional: Arc<dyn Tool> = Arc::new(fn_tool(
        super::extensions::spec("optional"),
        |_: Value, _| async { panic!("disabled tool ran") },
    ));
    let regular = fn_tool(super::extensions::spec("regular"), |_: Value, _| async {
        Ok(ToolOutput::default())
    });
    let rt = Runtime::builder(provider.clone(), model())
        .tools(vec![Arc::new(regular)])
        .reserve_tool(optional.spec())
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("toggles.db");
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("off").await.unwrap();
    s.set_tool_enabled(optional.clone(), true).await.unwrap();
    s.prompt("on").await.unwrap();
    s.set_tool_enabled(optional.clone(), false).await.unwrap();
    assert_eq!(s.prompt("off again").await.unwrap().text, "denied");
    let records = s.page(Seq(0), 64).await.unwrap();
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::ToolResult { call_id, status: ToolStatus::Error, .. } if call_id == "stale")));
    assert!(
        !records
            .iter()
            .any(|r| matches!(&r.entry, Entry::ToolIntent { .. }))
    );
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    s.set_tool_enabled(optional, true).await.unwrap();
    s.prompt("on again").await.unwrap();
    s.close().await.unwrap();
    let requests = provider.requests();
    let bodies: Vec<_> = requests
        .iter()
        .map(|req| ion_ai::codec::responses::encode_request(req).unwrap())
        .collect();
    assert_eq!(bodies.len(), 5);
    assert_eq!(bodies[0]["tools"][0]["name"], "optional");
    for (i, body) in bodies.iter().enumerate() {
        assert_eq!(body["tools"].to_string(), bodies[0]["tools"].to_string());
        assert_eq!(body["prompt_cache_key"], bodies[0]["prompt_cache_key"]);
        assert!(body.get("previous_response_id").is_none());
        if i == 1 || i == 4 {
            assert!(body.get("tool_choice").is_none());
        } else {
            assert_eq!(
                body["tool_choice"],
                json!({"type":"allowed_tools","mode":"auto",
                "tools":[{"type":"function","name":"regular"}]})
            );
        }
    }
    use ion_session::Journal;
    let db = ion_session::SqliteJournal::open_existing(&path).unwrap();
    let mut updates = 0;
    for record in db.all_records().unwrap() {
        if let Entry::ModelContext {
            change: Some(c), ..
        } = record.entry
            && let ion_ai::ContextChange::Update {
                removed, declared, ..
            } = *c
        {
            assert!(removed.is_empty() && declared.is_empty());
            updates += 1;
        }
    }
    assert_eq!(updates, 3);
}

#[tokio::test]
async fn root_reservations_never_enter_a_child_request() {
    let provider = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::new([
            calls(vec![call("1", "parent", json!({}))]),
            say("child"),
            say("parent"),
        ])),
        scope: Mutex::new(ReplayScope::new("native", None)),
    });
    let parent = fn_tool(
        super::extensions::spec("parent"),
        |_: Value, ctx: ToolContext| async move {
            ctx.spawn_child(ChildSession {
                tools: Some(vec![]),
                ..ChildSession::new("child")
            })
            .await
            .unwrap();
            Ok(ToolOutput::default())
        },
    );
    let rt = Runtime::builder(provider.clone(), model())
        .tools(vec![Arc::new(parent)])
        .reserve_tool(super::extensions::spec("optional"))
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    assert_eq!(s.prompt("delegate").await.unwrap().text, "parent");
    let reqs = provider.requests();
    assert_eq!(reqs[0].inactive_tools.len(), 1);
    assert!(reqs[1].tools.is_empty() && reqs[1].inactive_tools.is_empty());
    s.close().await.unwrap();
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
    assert!(reqs.iter().all(|r| r.store_responses));
    let mut held = (*reqs[0]).clone();
    held.messages.push(Message {
        role: Role::Assistant,
        parts: say("first").parts,
    });
    assert_eq!(c.prefix_len, held.messages.len());
    assert_eq!(c.prefix_hash, prefix_hash(&held));
    assert_eq!(reqs[1].messages[..c.prefix_len], held.messages);
    assert_eq!(reqs[1].messages[c.prefix_len..], [input("two")]);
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
            summarizer: Some(ion_agent::ResolvedModel::new(summarizer, model())),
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
    let records = s.page(Seq(0), 32).await.unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(&r.entry, Entry::ModelContext { change: None, .. }))
            .count(),
        2
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn scope_model_and_effort_changes_each_require_a_fresh_continuation() {
    let scope = ReplayScope::new("loopback-c", None);
    let p = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::new([
            said("first", "resp_1"),
            said("second", "resp_2"),
            said("third", "resp_3"),
            said("fourth", "resp_4"),
            said("fifth", "resp_5"),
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
    s.prompt("three").await.unwrap();
    s.set_effort(Some(Effort::High)).await.unwrap();
    s.prompt("four").await.unwrap();
    s.prompt("five").await.unwrap();
    let reqs = p.requests();
    assert_eq!(reqs.len(), 5);
    for (i, req) in reqs.iter().take(4).enumerate() {
        assert_eq!(req.continuation, None, "request {i}");
        assert_eq!(req.messages.len(), 2 * i + 1);
    }
    assert_eq!(reqs[2].model.model.0, "other");
    assert_eq!(reqs[2].effort, None);
    assert_eq!(reqs[3].effort, Some(Effort::High));
    assert_eq!(reqs[4].continuation.as_ref().unwrap().response_id, "resp_4");
    s.close().await.unwrap();
}

#[tokio::test]
async fn responses_default_to_full_stateless_replay() {
    let seen = responses_exchange(false, HookPipeline::default()).await;
    assert_eq!(seen.len(), 3);
    for (body, len) in seen.iter().zip([1, 3, 5]) {
        assert_eq!(body["store"], false);
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["input"].as_array().unwrap().len(), len);
    }
    assert_eq!(seen[1]["input"][2]["type"], "function_call_output");
}

#[tokio::test]
async fn normalized_calls_rebase_once_without_borrowing_the_original_item_id() {
    struct Normalize;
    impl Hook for Normalize {
        fn normalize_tool<'a>(&'a self, _: &'a PreToolCall) -> HookFuture<'a, Option<Value>> {
            Box::pin(async { Ok(Some(json!({"n": 7}))) })
        }
    }
    let seen = responses_exchange(true, HookPipeline::new(vec![Arc::new(Normalize)])).await;
    assert!(seen[1].get("previous_response_id").is_none());
    let call = &seen[1]["input"][1];
    assert_eq!(call["call_id"], "call_1");
    assert_eq!(call["arguments"], r#"{"n":7}"#);
    assert!(call.get("id").is_none());
    assert_eq!(seen[2]["previous_response_id"], "resp_2");
    assert_eq!(seen[3]["input"][1], *call);
}

async fn responses_exchange(store: bool, hooks: HookPipeline) -> Vec<Value> {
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
        chat_reasoning: None,
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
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
                let body: Value = serde_json::from_slice(&buf).unwrap();
                let stale = body["previous_response_id"] == "resp_2";
                seen.lock().unwrap().push(body);
                let reply = if stale {
                    format!(
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{MISSING}",
                        MISSING.len()
                    )
                } else {
                    n += 1;
                    let item = if n == 1 {
                        json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"probe","arguments":"{}","status":"completed"})
                    } else {
                        json!({"type":"message","id":format!("msg_{n}"),"status":"completed","role":"assistant","content":[{"type":"output_text","text":"answer"}]})
                    };
                    let event = json!({"type":"response.completed","response":{"id":format!("resp_{n}"),"output":[item]}});
                    let data = format!("data: {event}\n\n");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
                        data.len()
                    )
                };
                rx.get_mut().write_all(reply.as_bytes()).await.unwrap();
                rx.get_mut().shutdown().await.unwrap();
            }
        }
    });
    let probe = fn_tool(
        ToolSpec {
            name: "probe".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        |_: Value, _| async {
            Ok(ToolOutput {
                model_view: "observed".into(),
                ..Default::default()
            })
        },
    );
    let provider = HttpProvider::new(ep).unwrap();
    let provider = if store {
        provider.with_response_storage()
    } else {
        provider
    };
    let provider = Arc::new(provider);
    let rt = Runtime::builder(provider.clone(), model())
        .hooks(hooks)
        .tools(vec![Arc::new(probe)])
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
    if store {
        let mut other = model();
        other.model.0 = "other".into();
        s.set_model(provider, other, None, None, None)
            .await
            .unwrap();
        s.prompt("three").await.unwrap();
        s.prompt("four").await.unwrap();
    }
    s.close().await.unwrap();
    server.abort();
    seen.lock().unwrap().clone()
}

#[tokio::test]
async fn stale_previous_response_id_retries_with_full_body_exactly_once() {
    let seen = responses_exchange(true, HookPipeline::default()).await;
    assert_eq!(seen.len(), 6, "{seen:?}");
    // Switching models projects foreign replay metadata out of the new
    // prefix. The next request can still continue from that projected base.
    assert!(seen[4].get("previous_response_id").is_none());
    assert!(seen[4]["input"][1].get("id").is_none());
    assert_eq!(seen[5]["previous_response_id"], "resp_4");
    assert_eq!(seen[5]["input"].as_array().unwrap().len(), 1);
    assert!(seen.iter().all(|body| body["store"] == true));
    assert!(seen[0].get("previous_response_id").is_none());
    assert_eq!(seen[1]["previous_response_id"], "resp_1");
    assert_eq!(seen[1]["input"].as_array().unwrap().len(), 1, "{}", seen[1]);
    assert_eq!(seen[1]["input"][0]["type"], "function_call_output");
    assert_eq!(seen[1]["input"][0]["call_id"], "call_1");
    assert_eq!(seen[2]["previous_response_id"], "resp_2");
    assert_eq!(seen[2]["input"].as_array().unwrap().len(), 1, "{}", seen[2]);
    assert_eq!(seen[2]["input"][0]["content"][0]["text"], "two");
    assert!(seen[3].get("previous_response_id").is_none());
    let full = seen[3]["input"].as_array().unwrap();
    assert_eq!(full.len(), 5);
    assert_eq!(full[1]["type"], "function_call");
    assert_eq!(full[2], seen[1]["input"][0]);
    assert_eq!(full[3]["role"], "assistant");
    assert_eq!(full[4], seen[2]["input"][0]);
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

#[tokio::test]
async fn failed_turn_leaves_no_anchor_and_the_next_prompt_reprojects_in_full() {
    let down = || WireError::Transport("down".into());
    let p = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::from_streams([
            Err(down()),
            Err(down()),
            Err(down()),
            Err(down()),
            done(said("second", "resp_2")),
        ])),
        scope: Mutex::new(ReplayScope::new("loopback-failed", None)),
    });
    let rt = Runtime::builder(p.clone(), model())
        .retry(RetryPolicy {
            initial_delay: Duration::ZERO,
            ..RetryPolicy::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    assert!(matches!(
        s.prompt("one").await.unwrap().outcome,
        TurnOutcome::Failed(_)
    ));
    let out = s.prompt("two").await.unwrap();
    assert_eq!(out.outcome, TurnOutcome::Completed);
    let reqs = p.requests();
    // Four failed attempts, then the next prompt: no response_id ever
    // committed, so nothing may anchor the fresh full projection.
    assert_eq!(reqs.len(), 5);
    assert!(reqs[..4].iter().all(|r| r.continuation.is_none()));
    assert_eq!(reqs[4].continuation, None);
    assert_eq!(reqs[4].messages, vec![input("one"), input("two")]);
    s.close().await.unwrap();
}

#[tokio::test]
async fn overflow_prune_retry_drops_the_pre_prune_continuation() {
    // An unavailable summarizer forces the pure prune path: the retry
    // reprojects with stubbed tool output while the mid-turn anchor is
    // still live.
    struct Down;
    impl ModelProvider for Down {
        fn stream(&self, _: Arc<Request>) -> StreamFuture<'_> {
            Box::pin(std::future::pending())
        }
        fn available(&self) -> bool {
            false
        }
    }
    let batch = |ids: &[&str]| {
        Ok(Box::pin(stream::iter([Ok(StreamEvent::Done(calls(
            ids.iter()
                .map(|id| call(id, "large", json!({"id": id})))
                .collect(),
        )))])) as EventStream)
    };
    let mid = Response {
        parts: vec![call("b", "large", json!({"id": "b"}))],
        stop: StopReason::ToolUse,
        usage: None,
        response_id: Some("resp_mid".into()),
    };
    let p = Arc::new(Scoped {
        inner: Arc::new(ScriptedProvider::from_streams([
            batch(&["a"]),
            done(mid),
            Err(WireError::ContextOverflow("test window exceeded".into())),
            done(said("recovered", "resp_done")),
        ])),
        scope: Mutex::new(ReplayScope::new("loopback-prune", None)),
    });
    let tool = fn_tool(
        ToolSpec {
            name: "large".into(),
            description: String::new(),
            schema: json!({"type": "object"}),
        },
        |args: Value, _| async move {
            let text = args["id"].as_str().unwrap().repeat(20_000);
            Ok(ToolOutput {
                raw: Some(text.as_bytes().to_vec()),
                model_view: text,
                ..ToolOutput::default()
            })
        },
    );
    let rt = Runtime::builder(p.clone(), model())
        .tools(vec![Arc::new(tool)])
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(Arc::new(Down), model())),
            ..CompactionPolicy::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let out = s.prompt("one").await.unwrap();
    assert_eq!(out.outcome, TurnOutcome::Completed);
    let reqs = p.requests();
    assert_eq!(reqs.len(), 4);
    // The overflowed attempt still carried the live mid-turn anchor.
    assert!(matches!(
        &reqs[2].continuation,
        Some(c) if c.response_id == "resp_mid"
    ));
    // The pruned retry stubs the 20k tool output inside the anchor's
    // recorded prefix, so the continuation must be dropped, never attached
    // against the pre-prune prefix.
    assert_eq!(reqs[3].continuation, None);
    s.close().await.unwrap();
}

#[tokio::test]
async fn stop_during_model_dispatch_leaves_no_continuation_anchor() {
    struct Gate {
        entered: Arc<Notify>,
        blocked: AtomicBool,
        inner: Arc<ScriptedProvider>,
        scope: ReplayScope,
    }
    impl ModelProvider for Gate {
        fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
            if !self.blocked.swap(true, Ordering::SeqCst) {
                self.entered.notify_one();
                return Box::pin(std::future::pending());
            }
            self.inner.stream(req)
        }
        fn wire_format(&self) -> Option<WireFormat> {
            Some(WireFormat::Responses)
        }
        fn store_responses(&self) -> bool {
            true
        }
        fn replay_scope(&self) -> Option<ReplayScope> {
            Some(self.scope)
        }
    }
    let gate = Arc::new(Gate {
        entered: Arc::new(Notify::new()),
        blocked: AtomicBool::new(false),
        inner: Arc::new(ScriptedProvider::new([said("second", "resp_2")])),
        scope: ReplayScope::new("loopback-stop", None),
    });
    let rt = Runtime::builder(gate.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let turn = s.submit(input("one")).await.unwrap().turn();
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .unwrap();
    s.interrupt().await.unwrap();
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
    let out = s.prompt("two").await.unwrap();
    assert_eq!(out.outcome, TurnOutcome::Completed);
    // The stopped turn never committed a response, so the next prompt sends
    // a full projection without continuation.
    let reqs = gate.inner.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].continuation, None);
    assert_eq!(reqs[0].messages, vec![input("one"), input("two")]);
    s.close().await.unwrap();
}

#[tokio::test]
async fn hint_appearance_diverges_the_next_prefix_from_the_recorded_anchor() {
    let scope = ReplayScope::new("loopback-hint-appear", None);
    let mut r1 = said("first", "resp_1");
    r1.usage = Some(Usage {
        input: 70_000,
        ..Usage::default()
    });
    let mut r2 = said("second", "resp_2");
    r2.usage = Some(Usage {
        input: 70_500,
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
    let note = |r: &Request| {
        r.messages.last().is_some_and(
            |m| matches!(&m.parts[..], [ContentPart::Text(t)] if t.starts_with("[ctx ")),
        )
    };
    // Turn 1 stays under the hint threshold: clean anchor, no note.
    assert_eq!(reqs[0].continuation, None);
    assert!(!note(&reqs[0]));
    // Turn 2 crosses the threshold: the note is appended after the committed
    // prefix, so the previous anchor still attaches.
    assert!(matches!(&reqs[1].continuation, Some(c) if c.response_id == "resp_1"));
    assert!(note(&reqs[1]));
    // Turn 3's projection drops the ephemeral note the anchor recorded, so
    // the prefix diverges at the note slot: continuation must be None.
    assert!(!note(&reqs[2]));
    assert_eq!(reqs[2].continuation, None);
    s.close().await.unwrap();
}
