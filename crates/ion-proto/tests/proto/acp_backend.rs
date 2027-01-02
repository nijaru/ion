use super::*;
use ion_agent::{
    Decision, DecisionInbox, Effort, ExecutionBackend, Notice, RequestKind, RuntimeBuilder,
    ToolFacts,
};
use ion_session::{AgentUpdate, Entry, ItemKind, Seq, ToolStatus, Transcript, TurnOutcome};
use tokio::sync::mpsc;

#[path = "acp_bridge.rs"]
mod bridge;

fn route(name: &str) -> ModelRef {
    ModelRef {
        provider: ProviderId("antigravity".into()),
        model: ModelId(name.into()),
    }
}

fn user(s: &str) -> Message {
    Message {
        role: Role::User,
        parts: vec![ContentPart::Text(s.into())],
    }
}

struct Peers(mpsc::Receiver<Client>);

fn backend(id: &str) -> (ExecutionBackend, Peers) {
    let (backend, peers) = connector(id);
    (ExecutionBackend::Agent(Arc::new(backend)), peers)
}

fn connector(id: &str) -> (acp::AcpBackend, Peers) {
    let (tx, rx) = mpsc::channel(4);
    let backend = acp::AcpBackend::with_connector(id, move |_, permission_policy, server| {
        let tx = tx.clone();
        Box::pin(async move {
            let (client, peer) = connect(
                TransportConfig {
                    permission_policy,
                    mcp_servers: server.into_iter().collect(),
                    request_timeout: DEADLINE,
                    ..Default::default()
                },
                1024,
            );
            tx.try_send(peer).map_err(|_| ProtoError::Backpressure)?;
            Ok(client)
        })
    });
    (backend, Peers(rx))
}

fn options(model: &str, effort: &str) -> Value {
    json!({"sessionId":"s", "configOptions":[
        {"type":"select","category":"model","id":"engine","currentValue":model,"options":[{"value":"one"},{"value":"two"}]},
        {"type":"select","id":"thought_level","currentValue":effort,"options":[{"value":"low"},{"value":"high"}]}
    ]})
}

async fn request(peer: &mut Client, method: &str) -> Value {
    let req = peer.recv().await.0;
    assert_eq!(req["method"], method, "{req}");
    req
}

impl Peers {
    async fn initialize(&mut self, load: bool) -> Client {
        let mut peer = timeout(DEADLINE, self.0.recv()).await.unwrap().unwrap();
        let req = request(&mut peer, "initialize").await;
        reply(
            &mut peer,
            &req["id"],
            json!({"protocolVersion":1,"agentCapabilities":{"loadSession":load}}),
        )
        .await;
        peer
    }

    async fn fresh(&mut self) -> Client {
        let mut peer = self.initialize(true).await;
        let req = request(&mut peer, "session/new").await;
        reply(&mut peer, &req["id"], options("one", "low")).await;
        peer
    }
}

async fn update(peer: &mut Client, update: Value) {
    peer.send(json!({"jsonrpc":"2.0", "method":"session/update", "params":{"sessionId":"s", "update":update}})).await;
}

async fn answer(peer: &mut Client, req: &Value, text: &str) {
    update(
        peer,
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}),
    )
    .await;
    reply(peer, &req["id"], json!({"stopReason":"end_turn"})).await;
}

async fn wait(run: &ion_agent::Run) -> ion_agent::TurnSummary {
    timeout(DEADLINE, run.wait()).await.unwrap().unwrap()
}

#[tokio::test]
async fn unfinished_peer_tool_keeps_its_outcome_inside_the_observation_limit() {
    let (backend, mut peers) = backend("a");
    let session = RuntimeBuilder::new(backend, route("one"))
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("check")).await.unwrap();
    let mut peer = peers.fresh().await;
    let prompt = request(&mut peer, "session/prompt").await;
    update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"pending","title":"run","kind":"execute","rawInput":{"command":"x".repeat(1024)}})).await;
    for _ in 0..2 {
        update(&mut peer, json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"a".repeat(4*1024*1024-900)}})).await;
    }
    reply(&mut peer, &prompt["id"], json!({"stopReason":"end_turn"})).await;
    let outcome = wait(&run).await.outcome;
    let mut bytes = 0;
    let mut statuses = Vec::new();
    for record in session.page(Seq(0), 64).await.unwrap() {
        if let Entry::AgentProgress { update, .. } = record.entry {
            bytes += ion_ai::json_len(&update).unwrap();
            if let AgentUpdate::Tool { status, .. } = update {
                statuses.push(status);
            }
        }
    }
    assert!(bytes <= 8 * 1024 * 1024, "{bytes} bytes");
    assert_eq!(statuses, [None, Some(ToolStatus::Unknown)]);
    assert!(matches!(outcome, TurnOutcome::Failed(_)), "{outcome:?}");
    session.close().await.unwrap();
}

#[tokio::test]
async fn progress_titles_preserve_full_facts_and_initial_terminal_content_is_recorded() {
    let (backend, mut peers) = backend("a");
    let session = RuntimeBuilder::new(backend, route("one"))
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("check")).await.unwrap();
    let mut peer = peers.fresh().await;
    let prompt = request(&mut peer, "session/prompt").await;
    let command = "x".repeat(1500);
    update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"run","kind":"execute","rawInput":{"command":command}})).await;
    update(&mut peer, json!({"sessionUpdate":"tool_call_update","toolCallId":"t","title":"running","status":"in_progress"})).await;
    update(&mut peer, json!({"sessionUpdate":"tool_call_update","toolCallId":"t","title":"done","kind":"execute","status":"completed"})).await;
    update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"initial","title":"done","status":"completed","rawOutput":"fallback","content":[
        {"type":"content","content":{"type":"text","text":"first"}},
        {"type":"content","content":{"type":"text","text":"second"}}
    ]})).await;
    reply(&mut peer, &prompt["id"], json!({"stopReason":"end_turn"})).await;
    wait(&run).await;
    let mut replay = session.replay(Seq(0)).await.unwrap();
    let mut ids = Vec::new();
    while let Some(record) = replay.next().await.unwrap() {
        if let Entry::AgentProgress {
            update:
                AgentUpdate::Tool {
                    id,
                    facts,
                    output,
                    status: Some(_),
                    ..
                },
            ..
        } = record.entry
        {
            if id == "t" {
                assert_eq!(facts.as_deref(), Some(&ToolFacts::Command(command.clone())));
            } else {
                assert_eq!(output, "first\nsecond");
            }
            ids.push(id);
        }
    }
    assert_eq!(ids, ["t", "initial"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn oversized_terminal_output_preserves_failed_call_and_full_command() {
    let (backend, mut peers) = backend("a");
    let session = RuntimeBuilder::new(backend, route("one"))
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("check")).await.unwrap();
    let mut peer = peers.fresh().await;
    let prompt = request(&mut peer, "session/prompt").await;
    let command = format!("{} --check", "x".repeat(1500));
    update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"run","kind":"execute","rawInput":{"command":command}})).await;
    for _ in 0..2 {
        update(&mut peer, json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"a".repeat(4*1024*1024-2048)}})).await;
    }
    let output = "漢\n\0".repeat(512);
    update(&mut peer, json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"failed","rawOutput":output})).await;
    reply(&mut peer, &prompt["id"], json!({"stopReason":"end_turn"})).await;
    assert!(
        matches!(wait(&run).await.outcome, TurnOutcome::Failed(msg) if msg.contains("observation limit"))
    );
    let mut bytes = 0;
    let mut calls = Vec::new();
    let mut replay = session.replay(Seq(0)).await.unwrap();
    while let Some(record) = replay.next().await.unwrap() {
        if let Entry::AgentProgress { update, .. } = record.entry {
            bytes += ion_ai::json_len(&update).unwrap();
            if let AgentUpdate::Tool {
                occ,
                facts,
                status,
                output: preview,
                ..
            } = update
            {
                assert_eq!(facts.as_deref(), Some(&ToolFacts::Command(command.clone())));
                if status.is_some() {
                    assert!(
                        !preview.is_empty()
                            && preview.len() < output.len()
                            && output.starts_with(&preview)
                    );
                }
                calls.push((occ.unwrap(), status));
            }
        }
    }
    assert!(
        (8 * 1024 * 1024 - 5..=8 * 1024 * 1024).contains(&bytes),
        "{bytes}"
    );
    assert_eq!(
        calls,
        [(calls[0].0, None), (calls[0].0, Some(ToolStatus::Error))]
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn committed_stream_tools_and_review_are_projected_without_local_execution() {
    let (backend, mut peers) = backend("a");
    let host = DecisionInbox::default();
    let rt = RuntimeBuilder::new(backend, route("one"))
        .approval(host.sender())
        .build()
        .unwrap();
    let dir = Dir::new();
    let session = rt.open_new(dir.0.join("a.db")).await.unwrap();
    let mut observer = session.observe();
    let run = session.submit(user("check")).await.unwrap();
    let mut peer = peers.fresh().await;
    let prompt = request(&mut peer, "session/prompt").await;
    assert_eq!(
        prompt["params"]["prompt"],
        json!([{"type":"text","text":"check"}])
    );
    let history = session.history().unwrap();
    let head = history.head().unwrap();
    assert_eq!(head.agent.unwrap().external_session_id, "s");
    assert!(head.active.unwrap().agent_prompt.is_some());
    assert!(matches!(
        history.page(Seq(0), 1).unwrap()[0].entry,
        Entry::TurnStarted { .. }
    ));
    for (id, decision, option) in [(1, Decision::AllowOnce, "ok"), (2, Decision::Deny, "no")] {
        let mut req = permission(id);
        req["params"]["options"]
            .as_array_mut()
            .unwrap()
            .push(json!({"kind":"reject_once","optionId":"no","name":"Deny"}));
        let mut changed = host.subscribe();
        peer.send(req).await;
        timeout(DEADLINE, changed.changed()).await.unwrap().unwrap();
        let pending = host.pending();
        let RequestKind::Approval { call, .. } = &pending[0].kind else {
            panic!()
        };
        assert_eq!(call.args["rawInput"]["path"], "a");
        assert_eq!(pending[0].turn, run.turn());
        host.respond(pending[0].id, decision).unwrap();
        assert_eq!(peer.recv().await.0["result"]["outcome"]["optionId"], option);
    }
    for u in [
        json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking"}}),
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"checking "}}),
        json!({"sessionUpdate":"tool_call","kind":"execute","title":"test","toolCallId":"t","rawInput":{"command":"cargo test"}}),
        json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"in_progress","rawOutput":"running"}),
    ] {
        update(&mut peer, u).await;
    }
    timeout(DEADLINE, async {
        loop {
            if let Notice::Live { rev, tail, .. } = observer.recv().await.unwrap()
                && tail
                    .active_tools
                    .first()
                    .is_some_and(|a| a.output == "running")
            {
                assert_eq!(tail.text, "checking ");
                assert_eq!(tail.reasoning, "thinking");
                assert!(history.rev().unwrap() >= rev);
                break;
            }
        }
    })
    .await
    .unwrap();
    drop(observer);
    update(&mut peer, json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","rawOutput":"passed"})).await;
    answer(&mut peer, &prompt, "done").await;
    assert_eq!(wait(&run).await.text, "checking done");
    let mut transcript = Transcript::new();
    let mut replay = session.replay(Seq(0)).await.unwrap();
    let mut facts_seen = false;
    while let Some(rec) = replay.next().await.unwrap() {
        assert!(transcript.apply(&rec));
        assert!(!matches!(rec.entry, Entry::ToolIntent { .. }));
        if let Entry::AgentProgress {
            update:
                AgentUpdate::Tool {
                    status: Some(ToolStatus::Ok),
                    facts,
                    ..
                },
            ..
        } = rec.entry
        {
            assert_eq!(
                facts.as_deref(),
                Some(&ToolFacts::Command("cargo test".into()))
            );
            facts_seen = true;
        }
    }
    assert!(facts_seen);
    assert!(
        matches!(&transcript.items()[1].kind, ItemKind::Tool { preview, target: Some(cmd), .. } if preview == "passed" && cmd == "cargo test")
    );
    assert!(
        matches!(&transcript.last_reply().unwrap().parts[0], ContentPart::Reasoning { text, .. } if text == "thinking")
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn cancel_withdraws_review_but_waits_for_peer_settlement() {
    let (backend, mut peers) = backend("a");
    let host = DecisionInbox::default();
    let mut changes = host.subscribe();
    let session = RuntimeBuilder::new(backend, route("one"))
        .approval(host.sender())
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("go")).await.unwrap();
    let mut peer = peers.fresh().await;
    let prompt = request(&mut peer, "session/prompt").await;
    peer.send(permission(1)).await;
    timeout(DEADLINE, changes.changed()).await.unwrap().unwrap();
    assert!(run.request_stop().await.unwrap());
    peer.find(|msg| msg["method"] == "session/cancel").await;
    assert_eq!(session.status().await.unwrap().1, Some(run.turn()));
    reply(&mut peer, &prompt["id"], json!({"stopReason":"cancelled"})).await;
    assert_eq!(wait(&run).await.outcome, TurnOutcome::Stopped);
    assert!(!host.has_pending());
    let next = session.submit(user("after stop")).await.unwrap();
    let req = peer.find(|msg| msg["method"] == "session/prompt").await.0;
    assert_eq!(
        req["params"]["prompt"],
        json!([{"type":"text","text":"after stop"}])
    );
    answer(&mut peer, &req, "ready").await;
    assert_eq!(wait(&next).await.text, "ready");
    session.close().await.unwrap();
}

#[tokio::test]
async fn disconnect_never_retries_or_claims_a_confirmed_stop() {
    for stop in [false, true] {
        let (backend, mut peers) = backend("a");
        let session = RuntimeBuilder::new(backend, route("one"))
            .build()
            .unwrap()
            .open_memory()
            .await
            .unwrap();
        let run = session.submit(user("effect")).await.unwrap();
        let mut peer = peers.fresh().await;
        request(&mut peer, "session/prompt").await;
        if stop {
            assert!(run.request_stop().await.unwrap());
            request(&mut peer, "session/cancel").await;
        }
        drop(peer);
        assert!(
            matches!(wait(&run).await.outcome, TurnOutcome::Failed(e) if e.contains("unknown"))
        );
        assert!(peers.0.try_recv().is_err());
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn route_changes_handoff_and_reconfigure_only_the_same_peer() {
    let native = Arc::new(ScriptedProvider::new([say("native reply"), say("back")]));
    let session = Runtime::builder(native.clone(), model())
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    session.prompt("original").await.unwrap();
    let (a, mut peers) = backend("a");
    session
        .set_backend(a.clone(), route("one"), None, None, None)
        .await
        .unwrap();
    let run = session.submit(user("continue")).await.unwrap();
    let mut peer = peers.fresh().await;
    let first = request(&mut peer, "session/prompt").await;
    let handoff = first["params"]["prompt"][0]["text"].as_str().unwrap();
    assert!(
        handoff.contains("original")
            && handoff.contains("native reply")
            && !handoff.contains("continue")
    );
    answer(&mut peer, &first, "peer reply").await;
    wait(&run).await;
    session
        .set_backend(a, route("two"), None, Some(Effort::High), None)
        .await
        .unwrap();
    let run = session.submit(user("again")).await.unwrap();
    for (key, value, level) in [("engine", "two", "low"), ("thought_level", "high", "high")] {
        let req = request(&mut peer, "session/set_config_option").await;
        assert_eq!(
            req["params"],
            json!({"sessionId":"s","configId":key,"value":value})
        );
        reply(&mut peer, &req["id"], options("two", level)).await;
    }
    let next = request(&mut peer, "session/prompt").await;
    assert_eq!(next["params"]["prompt"].as_array().unwrap().len(), 1);
    answer(&mut peer, &next, "second reply").await;
    wait(&run).await;
    let (b, mut other) = backend("b");
    session
        .set_backend(b, route("one"), None, None, None)
        .await
        .unwrap();
    let run = session.submit(user("switch")).await.unwrap();
    let mut peer = other.fresh().await;
    let req = request(&mut peer, "session/prompt").await;
    assert!(
        req["params"]["prompt"][0]["text"]
            .as_str()
            .unwrap()
            .contains("second reply")
    );
    answer(&mut peer, &req, "other peer").await;
    wait(&run).await;
    session
        .set_model(native.clone(), model(), None, None, None)
        .await
        .unwrap();
    assert_eq!(session.prompt("return").await.unwrap().text, "back");
    assert!(
        native.requests()[1]
            .messages
            .iter()
            .any(|m| m.text() == "other peer")
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn rejected_envelopes_preserve_the_saved_peer_without_prompt_intent() {
    let dir = Dir::new();
    let path = dir.0.join("session.db");
    let (backend, mut peers) = backend("a");
    let runtime = RuntimeBuilder::new(backend, route("one")).build().unwrap();
    let session = runtime.open_new(&path).await.unwrap();
    let err = session.compact(None).await.unwrap_err();
    assert!(err.to_string().contains("Peer manages its own context"));
    let run = session.submit(user("first")).await.unwrap();
    let mut peer = peers.fresh().await;
    let req = request(&mut peer, "session/prompt").await;
    answer(&mut peer, &req, "prior response").await;
    wait(&run).await;
    session.close().await.unwrap();
    let mut image = user("inspect");
    image.parts.push(ContentPart::Image(ion_ai::ImageData {
        media_type: "image/png".into(),
        data_b64: "AAAA".into(),
    }));
    for (input, expected) in [
        (image, "Unsupported ACP"),
        (user(&"x".repeat(MAX_LINE_BYTES)), "byte limit"),
    ] {
        let session = runtime.open_existing(&path).await.unwrap();
        let before = session.revision().await.unwrap();
        let run = session.submit(input).await.unwrap();
        let mut loaded = peers.initialize(true).await;
        let req = request(&mut loaded, "session/load").await;
        assert_eq!(req["params"]["sessionId"], "s");
        reply(&mut loaded, &req["id"], options("one", "low")).await;
        let end = wait(&run).await;
        assert!(
            read_line_lf(&mut loaded.rx, &mut loaded.buf, MAX_LINE_BYTES)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            matches!(&end.outcome, TurnOutcome::Failed(e) if e.contains(expected)),
            "{end:?}"
        );
        assert_eq!(end.agent_error, Some(ion_agent::AgentErrorKind::Other));
        assert!(
            !session
                .page(before, 32)
                .await
                .unwrap()
                .iter()
                .any(|r| matches!(
                    r.entry,
                    Entry::AgentPrompt { .. } | Entry::AgentInterrupted { .. }
                ))
        );
        assert_eq!(
            session
                .history()
                .unwrap()
                .head()
                .unwrap()
                .agent
                .unwrap()
                .external_session_id,
            "s"
        );
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn reopen_loads_exact_peer_id_and_never_replaces_a_failed_load() {
    use ion_agent::AgentErrorKind::{AuthRequired, Other, ResumeUnsupported, SessionNotFound};
    let dir = Dir::new();
    let path = dir.0.join("session.db");
    let (backend, mut peers) = backend("a");
    let runtime = RuntimeBuilder::new(backend, route("one")).build().unwrap();
    let session = runtime.open_new(&path).await.unwrap();
    let run = session.submit(user("first")).await.unwrap();
    let mut peer = peers.fresh().await;
    let req = request(&mut peer, "session/prompt").await;
    answer(&mut peer, &req, "prior response").await;
    wait(&run).await;
    session.close().await.unwrap();

    for (code, expected, notice) in [
        (Some(-32000), AuthRequired, "Sign in with antigravity first"),
        (Some(-32002), SessionNotFound, "session not found"),
        (
            Some(-32601),
            ResumeUnsupported,
            "does not support session resume",
        ),
        (None, ResumeUnsupported, "session/load not advertised"),
        (Some(-32603), Other, "peer error"),
    ] {
        let session = runtime.open_existing(&path).await.unwrap();
        let run = session.submit(user("load")).await.unwrap();
        let mut peer = peers.initialize(code.is_some()).await;
        if let Some(code) = code {
            let req = request(&mut peer, "session/load").await;
            assert_eq!(req["params"]["sessionId"], "s");
            peer.send(
                json!({"jsonrpc":"2.0","id":req["id"],"error":{"code":code,"message":"refused"}}),
            )
            .await;
        }
        peer.eof().await;
        let result = wait(&run).await;
        assert_eq!(result.agent_error, Some(expected));
        assert!(
            matches!(result.outcome, TurnOutcome::Failed(ref e) if e.contains(notice)),
            "{result:?}"
        );
        assert_eq!(
            session
                .history()
                .unwrap()
                .head()
                .unwrap()
                .agent
                .unwrap()
                .external_session_id,
            "s"
        );
        assert!(peers.0.try_recv().is_err());
        session.close().await.unwrap();
    }
    let session = runtime.open_existing(&path).await.unwrap();
    let run = session.submit(user("retry")).await.unwrap();
    let mut peer = peers.initialize(true).await;
    let req = request(&mut peer, "session/load").await;
    assert_eq!(req["params"]["sessionId"], "s");
    update(&mut peer, json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ignored replay"}})).await;
    reply(&mut peer, &req["id"], options("one", "low")).await;
    let req = request(&mut peer, "session/prompt").await;
    assert_eq!(
        req["params"]["prompt"],
        json!([{"type":"text","text":"retry"}])
    );
    answer(&mut peer, &req, "continued").await;
    assert_eq!(wait(&run).await.text, "continued");
    session.close().await.unwrap();
}

#[tokio::test]
async fn private_operator_keeps_the_exact_live_conversation() {
    let (backend, mut peers) = backend("a");
    let tool = ion_agent::fn_tool(
        ion_agent::ToolSpec {
            name: "bash".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        |args: Value, _| async move {
            Ok(ion_agent::ToolOutput {
                model_view: args["command"].to_string(),
                ..Default::default()
            })
        },
    );
    let dir = Dir::new();
    let session = RuntimeBuilder::new(backend, route("one"))
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap()
        .open_new(dir.0.join("operator.db"))
        .await
        .unwrap();
    let run = session.submit(user("first")).await.unwrap();
    let mut peer = peers.fresh().await;
    let req = request(&mut peer, "session/prompt").await;
    assert_eq!(req["params"]["sessionId"], "s");
    answer(&mut peer, &req, "started").await;
    wait(&run).await;
    let history = session.history().unwrap();
    let binding = history.head().unwrap().agent.unwrap();
    for _ in 0..2 {
        let run = session
            .run_tool(ion_session::OperatorCall {
                tool: "bash".into(),
                args: json!({"command":"git status"}),
                include_in_context: false,
            })
            .await
            .unwrap();
        assert_eq!(wait(&run).await.outcome, TurnOutcome::Completed);
        assert_eq!(history.head().unwrap().agent.as_ref(), Some(&binding));
    }
    let run = session.submit(user("next")).await.unwrap();
    let req = request(&mut peer, "session/prompt").await;
    assert_eq!(req["params"]["sessionId"], binding.external_session_id);
    assert_eq!(
        req["params"]["prompt"],
        json!([{"type":"text","text":"next"}])
    );
    answer(&mut peer, &req, "continued").await;
    assert_eq!(wait(&run).await.text, "continued");
    let run = session
        .run_tool(ion_session::OperatorCall {
            tool: "bash".into(),
            args: json!({"command":"public output"}),
            include_in_context: true,
        })
        .await
        .unwrap();
    wait(&run).await;
    let run = session.submit(user("public")).await.unwrap();
    let req = request(&mut peer, "session/prompt").await;
    let context = req["params"]["prompt"][0]["text"].as_str().unwrap();
    assert!(context.contains("public output") && !context.contains("git status"));
    answer(&mut peer, &req, "received").await;
    wait(&run).await;
    assert!(peers.0.try_recv().is_err());
    session.close().await.unwrap();
}

#[tokio::test]
async fn fixed_peer_accepts_default_without_sending_a_model_option() {
    let (backend, mut peers) = backend("fixed");
    let session = RuntimeBuilder::new(backend, route("default"))
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("first")).await.unwrap();
    let mut peer = peers.initialize(false).await;
    let req = request(&mut peer, "session/new").await;
    reply(&mut peer, &req["id"], json!({"sessionId":"s"})).await;
    let req = request(&mut peer, "session/prompt").await;
    answer(&mut peer, &req, "fixed").await;
    assert_eq!(wait(&run).await.text, "fixed");
    session.close().await.unwrap();
}

#[tokio::test]
async fn effort_is_validated_against_the_selected_models_live_options() {
    let (backend, mut peers) = backend("a");
    let session = RuntimeBuilder::new(backend, route("two"))
        .effort(Effort::High)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("do not dispatch")).await.unwrap();
    let mut peer = peers.fresh().await;
    let req = request(&mut peer, "session/set_config_option").await;
    assert_eq!(req["params"]["value"], "two");
    // The initial model advertised high, but switching removed that option.
    let mut selected = options("two", "low");
    selected["configOptions"].as_array_mut().unwrap().pop();
    reply(&mut peer, &req["id"], selected).await;
    peer.eof().await;
    let end = wait(&run).await;
    assert_eq!(
        end.agent_error,
        Some(ion_agent::AgentErrorKind::UnsupportedEffort(Effort::High))
    );
    assert!(
        matches!(end.outcome, TurnOutcome::Failed(e) if e.contains("does not offer thinking level high"))
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn family_without_literal_requires_confirmed_current_or_explicit_effort() {
    for current in ["other", "family-high"] {
        let (backend, mut peers) = backend("a");
        let session = RuntimeBuilder::new(backend, route("family"))
            .build()
            .unwrap()
            .open_memory()
            .await
            .unwrap();
        let run = session.submit(user("first")).await.unwrap();
        let mut peer = peers.initialize(false).await;
        let req = request(&mut peer, "session/new").await;
        reply(&mut peer, &req["id"], json!({"sessionId":"s","configOptions":[{"type":"select","id":"model","currentValue":current,"options":[{"value":"family-low"},{"value":"family-high"},{"value":"other"}]}]})).await;
        if current == "other" {
            peer.eof().await;
            assert!(
                matches!(wait(&run).await.outcome, TurnOutcome::Failed(e) if e.contains("choose a thinking level"))
            );
        } else {
            let req = request(&mut peer, "session/prompt").await;
            answer(&mut peer, &req, "default").await;
            assert_eq!(wait(&run).await.text, "default");
        }
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn crash_after_prompt_intent_can_only_recover_unknown() {
    use ion_session::{AgentBinding, CommitPlan, SessionId};
    let dir = Dir::new();
    let path = dir.0.join("cut.db");
    let (backend, mut peers) = backend("a");
    let runtime = RuntimeBuilder::new(backend, route("one")).build().unwrap();
    let mut journal = SqliteJournal::open_new(&path, SessionId("cut".into())).unwrap();
    let start = TurnMachine::step(
        &journal.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: user("do not repeat"),
            authority: runtime.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap()
    .into_plan()
    .unwrap();
    journal.commit(start).unwrap();
    let head = journal.head().unwrap();
    let active = head.active.as_ref().unwrap();
    let intent = Entry::AgentPrompt {
        turn: active.turn,
        attempt: active.in_flight_attempt.unwrap(),
        binding: Some(AgentBinding {
            owner: head.session.clone(),
            workspace: None,
            provider: route("one").provider,
            peer_id: "a".into(),
            external_session_id: "s".into(),
        }),
    };
    journal
        .commit(CommitPlan::new(&head, vec![intent.clone()]))
        .unwrap();
    assert!(
        journal
            .commit(CommitPlan::new(&journal.head().unwrap(), vec![intent]))
            .is_err()
    );
    drop(journal);
    let session = runtime.open_existing(&path).await.unwrap();
    let target = session.recovery().await.unwrap().unwrap();
    let run = session
        .resume(target, CancellationToken::new())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(wait(&run).await.outcome, TurnOutcome::Failed(e) if e.contains("unknown")));
    assert!(peers.0.try_recv().is_err());
    assert!(session.history().unwrap().head().unwrap().agent.is_none());
    assert!(session.recovery().await.unwrap().is_none());
    session.close().await.unwrap();
}

#[tokio::test]
async fn steering_is_delivered_once_before_follow_up() {
    let (backend, mut peers) = backend("a");
    let session = RuntimeBuilder::new(backend, route("one"))
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("start")).await.unwrap();
    let mut peer = peers.fresh().await;
    let first = request(&mut peer, "session/prompt").await;
    let mut draft = session.queue_steer(run.turn(), user("correction"));
    let follow = session.follow_up(user("later"));
    let (follow, ()) = tokio::join!(follow, async {
        answer(&mut peer, &first, "initial").await;
        let steer = request(&mut peer, "session/prompt").await;
        assert_eq!(
            steer["params"]["prompt"],
            json!([{"type":"text","text":"correction"}])
        );
        assert!(draft.try_result().unwrap().is_ok());
        answer(&mut peer, &steer, "corrected").await;
    });
    assert_eq!(wait(&run).await.final_text(), Some("corrected"));
    let req = request(&mut peer, "session/prompt").await;
    assert_eq!(
        req["params"]["prompt"],
        json!([{"type":"text","text":"later"}])
    );
    answer(&mut peer, &req, "final").await;
    assert_eq!(wait(&follow.unwrap()).await.text, "final");
    session.close().await.unwrap();
}
