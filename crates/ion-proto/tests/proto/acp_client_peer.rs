use ion_proto::acp::client::{PermissionPolicy::*, ToolPhase};

use super::*;

#[path = "acp_backend.rs"]
mod backend;

async fn reply(peer: &mut Client, id: &Value, result: Value) {
    peer.send(json!({"jsonrpc":"2.0", "id":id, "result":result}))
        .await;
}

#[tokio::test]
async fn mcp_servers_and_grouped_model_options_on_new_and_load() {
    let servers = vec![json!({"name":"workspace","command":"bridge","args":["stdio"],"env":[]})];
    let (client, mut peer) = connect(
        TransportConfig {
            mcp_servers: servers.clone(),
            ..Default::default()
        },
        128,
    );
    let task = tokio::spawn(async move {
        for method in ["session/new", "session/load"] {
            let req = peer.recv().await.0;
            assert_eq!(req["method"], method);
            assert_eq!(req["params"]["mcpServers"], json!(servers));
            reply(
                &mut peer,
                &req["id"],
                json!({"sessionId":"s","configOptions":[{
                    "id":"engine", "type":"select", "category":"model", "options":[
                        {"group":"g", "options":[{"value":"v/1", "name":"One"}]},
                        {"value":"v/2", "name":"Two"}
                    ]
                }]}),
            )
            .await;
        }
    });
    let cwd = std::path::Path::new("/");
    let session = client.new_session(cwd).await.unwrap();
    let loaded = client.load_session(&session.id, cwd, |_| {}).await.unwrap();
    for snapshot in [session, loaded] {
        let select = snapshot.model_select().unwrap().unwrap();
        assert_eq!(select.id, "engine");
        assert_eq!(select.choices, [("v/1", "One"), ("v/2", "Two")]);
    }
    task.await.unwrap();
    client.close().await.unwrap();
}

fn permission(id: u64) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "method":"session/request_permission","params":{
        "sessionId":"s", "toolCall":{"toolCallId":"t", "rawInput":{"path":"a"}},
        "options":[{"kind":"allow_once", "optionId":"ok", "name":"Allow once"}]
    }})
}

#[tokio::test]
async fn local_cancel_revokes_permissions_before_prompt_sends_cancel() {
    let (host, mut reviews) = tokio::sync::mpsc::channel(1);
    for policy in [AllowOnce, Review(host)] {
        let (client, mut peer) = connect(
            TransportConfig {
                permission_policy: policy,
                ..Default::default()
            },
            4096,
        );
        let cancel = CancellationToken::new();
        {
            let mut prompt = Box::pin(client.prompt("s", text("go"), cancel.clone(), |_| {}));
            assert!(futures_util::poll!(&mut prompt).is_pending());
            let req = peer.recv().await.0;
            // Leave the prompt future unpolled: begin_cancel hasn't run yet.
            cancel.cancel();
            peer.send(permission(1)).await;
            assert_eq!(
                peer.recv().await.0["result"]["outcome"]["outcome"],
                "cancelled"
            );
            assert!(reviews.try_recv().is_err());
            reply(&mut peer, &req["id"], json!({"stopReason":"cancelled"})).await;
            prompt.await.unwrap();
        }
        client.close().await.unwrap();
    }
}

#[tokio::test]
async fn oversized_permission_id_is_rejected_without_ending_the_connection() {
    let (client, mut peer) = connect(TransportConfig::default(), 4096);
    let mut req = permission(1);
    req["id"] = json!("\n".repeat(2048));
    peer.send(req).await;
    let (err, bytes) = peer.recv().await;
    assert!(bytes < 256);
    assert_eq!(err.get("id"), Some(&Value::Null));
    assert_eq!(err["error"]["code"], -32600);
    peer.send(permission(2)).await;
    assert_eq!(peer.recv().await.0["id"], 2);
    client.close().await.unwrap();
}

#[tokio::test]
async fn review_does_not_block_stream_and_only_offered_options_are_selected() {
    let (host, mut reviews) = tokio::sync::mpsc::channel(1);
    let (client, mut peer) = connect(
        TransportConfig {
            permission_policy: Review(host),
            ..Default::default()
        },
        128,
    );
    let (tx, mut updates) = tokio::sync::mpsc::unbounded_channel();
    let prompt = client.prompt("s", text("go"), CancellationToken::new(), |u| {
        tx.send(u).unwrap()
    });
    let exchange = async {
        let prompt = peer.recv().await.0;
        peer.send(permission(1)).await;
        let request = reviews.recv().await.unwrap();
        assert_eq!(request.session_id, "s");
        assert_eq!(request.tool_call["rawInput"]["path"], "a");
        assert_eq!(request.options()[0].kind, "allow_once");
        assert_eq!(request.options()[0].name, "Allow once");
        for update in [
            json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"think"}}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"answer"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"read","rawInput":{"path":"a"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"in_progress"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","rawOutput":42}),
        ] {
            peer.send(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":update}})).await;
        }
        assert_eq!(
            updates.recv().await.unwrap(),
            SessionUpdate::AgentThoughtChunk("think".into())
        );
        assert_eq!(
            updates.recv().await.unwrap(),
            SessionUpdate::AgentMessageChunk("answer".into())
        );
        for phase in [
            ToolPhase::Started,
            ToolPhase::Progress,
            ToolPhase::Completed,
        ] {
            let update = updates.recv().await.unwrap();
            let event = update.tool().unwrap();
            assert_eq!(event.id, "t");
            assert_eq!(event.phase, phase);
            if phase == ToolPhase::Completed {
                assert_eq!(event.output, Some(&json!(42)));
            }
        }
        assert!(request.select("ok"));
        assert_eq!(peer.recv().await.0["result"]["outcome"]["optionId"], "ok");
        peer.send(permission(2)).await;
        assert!(!reviews.recv().await.unwrap().select("not-offered"));
        assert_eq!(
            peer.recv().await.0["result"]["outcome"]["outcome"],
            "cancelled"
        );
        reply(&mut peer, &prompt["id"], json!({"stopReason":"end_turn"})).await;
    };
    timeout(DEADLINE, async {
        tokio::join!(prompt, exchange).0.unwrap()
    })
    .await
    .unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn cancel_withdraws_pending_review_without_waiting_for_host() {
    let (host, mut reviews) = tokio::sync::mpsc::channel(1);
    let (client, mut peer) = connect(
        TransportConfig {
            permission_policy: Review(host),
            ..Default::default()
        },
        128,
    );
    let cancel = CancellationToken::new();
    let prompt = client.prompt("s", text("go"), cancel.clone(), |_| {});
    let exchange = async {
        let req = peer.recv().await.0;
        peer.send(permission(8)).await;
        let mut request = reviews.recv().await.unwrap();
        cancel.cancel();
        assert_eq!(peer.recv().await.0["method"], "session/cancel");
        request.closed().await;
        assert!(!request.select("ok"));
        assert_eq!(
            peer.recv().await.0["result"]["outcome"]["outcome"],
            "cancelled"
        );
        reply(&mut peer, &req["id"], json!({"stopReason":"cancelled"})).await;
    };
    timeout(DEADLINE, async {
        tokio::join!(prompt, exchange).0.unwrap()
    })
    .await
    .unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn permissions_and_unknown_methods_do_not_block_prompt_updates() {
    for (policy, option) in [
        (Cancel, None),
        (AllowOnce, Some("allow")),
        (Reject, Some("reject")),
        (AllowAlways, None),
    ] {
        let (client, mut peer) = connect(
            TransportConfig {
                permission_policy: policy,
                ..TransportConfig::default()
            },
            64,
        );
        let task = tokio::spawn(async move {
            let req = peer.recv().await.0;
            assert_eq!(req["method"], "session/prompt");
            assert_eq!(
                req["params"]["prompt"],
                json!([
                    {"type":"text", "text":"work"},
                    {"type":"resource_link", "uri":"file:///notes", "name":"notes"},
                    {"type":"image", "data":"AA==", "mimeType":"image/png"},
                ])
            );
            for (id, method) in [
                (json!(req["id"]), "session/request_permission"),
                (json!("fs"), "fs/read_text_file"),
                (json!("term"), "terminal/create"),
            ] {
                peer.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":{
                        "sessionId":"s",
                        "toolCall":{"toolCallId":"t1"},
                        "options":[
                            {"kind":"reject_always", "optionId":"reject-sticky", "name":"Reject always"},
                            {"kind":"allow_once", "optionId":"allow", "name":"Allow once"},
                            {"kind":"reject_once", "optionId":"reject", "name":"Reject once"},
                        ]
                    }}))
                    .await;
                let res = peer.recv().await.0;
                assert_eq!(res["id"], id);
                if method == "session/request_permission" {
                    assert_eq!(
                        res["result"]["outcome"],
                        match option {
                            Some(id) => json!({"outcome":"selected", "optionId":id}),
                            None => json!({"outcome":"cancelled"}),
                        }
                    );
                } else {
                    assert_eq!(res["error"]["code"], -32601);
                }
            }
            for session in ["other", "s"] {
                peer.send(
                    json!({"jsonrpc":"2.0", "method":"session/update", "params":{
                        "sessionId":session, "update":{"sessionUpdate":"future_update","detail":42}
                    }}),
                )
                .await;
            }
            reply(&mut peer, &req["id"], json!({"stopReason":"end_turn"})).await;
        });
        let mut blocks = text("work");
        blocks.push(PromptBlock::ResourceLink {
            uri: "file:///notes".into(),
            name: "notes".into(),
        });
        blocks.push(PromptBlock::Image {
            data_b64: "AA==".into(),
            media_type: "image/png".into(),
        });
        let mut updates = Vec::new();
        let out = timeout(
            DEADLINE,
            client.prompt("s", blocks, CancellationToken::new(), |u| updates.push(u)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out.stop_reason, "end_turn");
        assert_eq!(
            updates,
            vec![SessionUpdate::Other {
                kind: "future_update".into(),
                raw: json!({"sessionUpdate":"future_update","detail":42})
            }]
        );
        assert_eq!(serde_json::to_value(&updates[0]).unwrap()["kind"], "other");
        timeout(DEADLINE, task).await.unwrap().unwrap();
        client.close().await.unwrap();
    }
}

#[tokio::test]
async fn initialize_validates_version_and_parses_auth_methods() {
    let (client, mut peer) = connect(TransportConfig::default(), 256);
    let task = tokio::spawn(async move {
        for version in [1, 2] {
            let req = peer.recv().await.0;
            assert_eq!(req["params"]["protocolVersion"], 1);
            assert_eq!(req["params"]["clientInfo"]["name"], "ion");
            assert_eq!(
                req["params"]["clientCapabilities"],
                json!({"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false})
            );
            reply(&mut peer, &req["id"], json!({"protocolVersion":version,"authMethods":[{"id":"login","name":"Log in","description":"sign in"}]})).await;
        }
        let req = peer.recv().await.0;
        assert_eq!(req["method"], "authenticate");
        assert_eq!(req["params"]["methodId"], "login");
        reply(&mut peer, &req["id"], json!({})).await;
    });
    let info = client.initialize().await.unwrap();
    assert!(!info.load_session && !info.prompt_image);
    assert_eq!(info.auth_methods[0].id, "login");
    assert_eq!(info.auth_methods[0].description.as_deref(), Some("sign in"));
    assert!(
        matches!(client.initialize().await, Err(ProtoError::Protocol(msg)) if msg.contains("version 2"))
    );
    client.authenticate(&info.auth_methods[0].id).await.unwrap();
    timeout(DEADLINE, task).await.unwrap().unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn oversized_frames_are_rejected_in_both_directions() {
    let (client, mut peer) = connect(TransportConfig::default(), 4096);
    let out = client
        .prompt(
            "s",
            text(&"x".repeat(MAX_LINE_BYTES)),
            CancellationToken::new(),
            |_| {},
        )
        .await;
    assert!(matches!(out, Err(ProtoError::FrameTooLarge)));
    let task = tokio::spawn(async move {
        assert_eq!(peer.recv().await.0["method"], "initialize");
        peer.tx
            .write_all(&vec![b'x'; MAX_LINE_BYTES + 1])
            .await
            .unwrap();
        // The client must reject the line even if the peer never sends LF or closes its writer.
        assert!(
            read_line_lf(&mut peer.rx, &mut peer.buf, MAX_LINE_BYTES)
                .await
                .unwrap()
                .is_none()
        );
    });
    assert!(matches!(
        timeout(DEADLINE, client.initialize()).await.unwrap(),
        Err(ProtoError::FrameTooLarge)
    ));
    timeout(DEADLINE, task).await.unwrap().unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn cancel_timeout_fences_unsettled_session_and_notifies_once() {
    let (client, mut peer) = connect(
        TransportConfig {
            cancel_timeout: Duration::from_millis(50),
            ..TransportConfig::default()
        },
        256,
    );
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            assert_eq!(peer.recv().await.0["method"], "session/prompt");
            cancel.cancel();
            assert_eq!(
                peer.recv().await.0,
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}})
            );
            assert!(
                read_line_lf(&mut peer.rx, &mut peer.buf, MAX_LINE_BYTES)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    });
    assert!(matches!(
        client.prompt("s", text("work"), cancel, |_| {}).await,
        Err(ProtoError::Timeout("session/cancel"))
    ));
    assert!(matches!(
        client
            .prompt("s", text("again"), CancellationToken::new(), |_| {})
            .await,
        Err(ProtoError::Disconnected(_))
    ));
    timeout(DEADLINE, task).await.unwrap().unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn malformed_and_inactive_permissions_are_rejected_or_cancelled() {
    let (client, mut peer) = connect(
        TransportConfig {
            permission_policy: AllowOnce,
            ..TransportConfig::default()
        },
        256,
    );
    let cancel = CancellationToken::new();
    let ready = Arc::new(tokio::sync::Notify::new());
    let task = tokio::spawn({
        let (cancel, ready) = (cancel.clone(), ready.clone());
        async move {
            // Permission with no active prompt -> cancelled even under AllowOnce.
            peer.send(json!({
                "jsonrpc":"2.0", "id":"idle", "method":"session/request_permission",
                "params":{
                    "sessionId":"s",
                    "toolCall":{"toolCallId":"t0"},
                    "options":[{"kind":"allow_once","optionId":"allow","name":"Allow"}]
                }
            }))
            .await;
            let res = peer.recv().await.0;
            assert_eq!(res["id"], "idle");
            assert_eq!(res["result"]["outcome"], json!({"outcome":"cancelled"}));

            // Malformed permission payloads -> -32602.
            for (id, params) in [
                (
                    "no_session",
                    json!({"toolCall":{"toolCallId":"t1"}, "options":[{"kind":"allow_once","optionId":"a","name":"Allow"}]}),
                ),
                (
                    "no_tool",
                    json!({"sessionId":"s", "options":[{"kind":"allow_once","optionId":"a","name":"Allow"}]}),
                ),
                (
                    "empty_tool_call",
                    json!({"sessionId":"s", "toolCall":{}, "options":[{"kind":"allow_once","optionId":"a","name":"Allow"}]}),
                ),
                (
                    "empty_opts",
                    json!({"sessionId":"s", "toolCall":{"toolCallId":"t1"}, "options":[]}),
                ),
                (
                    "no_name",
                    json!({"sessionId":"s", "toolCall":{"toolCallId":"t1"}, "options":[{"kind":"allow_once","optionId":"a"}]}),
                ),
                (
                    "dup_id",
                    json!({"sessionId":"s", "toolCall":{"toolCallId":"t1"}, "options":[
                        {"kind":"allow_once","optionId":"same","name":"Allow"},
                        {"kind":"reject_once","optionId":"same","name":"Reject"}
                    ]}),
                ),
                (
                    "bad_opt",
                    json!({"sessionId":"s", "toolCall":{"toolCallId":"t1"}, "options":[{"optionId":"a","name":"Allow"}]}),
                ),
            ] {
                peer.send(json!({
                    "jsonrpc":"2.0", "id":id, "method":"session/request_permission", "params":params
                }))
                .await;
                let res = peer.recv().await.0;
                assert_eq!(res["id"], id);
                assert_eq!(res["error"]["code"], -32602, "{res}");
            }

            ready.notify_one();
            let req = peer.recv().await.0;
            assert_eq!(req["method"], "session/prompt");

            // Permission for a different session -> cancelled.
            peer.send(json!({
                "jsonrpc":"2.0", "id":"other", "method":"session/request_permission",
                "params":{
                    "sessionId":"other",
                    "toolCall":{"toolCallId":"t1"},
                    "options":[{"kind":"allow_once","optionId":"allow","name":"Allow"}]
                }
            }))
            .await;
            let res = peer.recv().await.0;
            assert_eq!(res["id"], "other");
            assert_eq!(res["result"]["outcome"], json!({"outcome":"cancelled"}));

            // Cancel the prompt, wait for session/cancel, then request permission -> cancelled.
            cancel.cancel();
            assert_eq!(
                peer.recv().await.0,
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}})
            );
            peer.send(json!({
                "jsonrpc":"2.0", "id":"after_cancel", "method":"session/request_permission",
                "params":{
                    "sessionId":"s",
                    "toolCall":{"toolCallId":"t2"},
                    "options":[{"kind":"allow_once","optionId":"allow","name":"Allow"}]
                }
            }))
            .await;
            let res = peer.recv().await.0;
            assert_eq!(res["id"], "after_cancel");
            assert_eq!(res["result"]["outcome"], json!({"outcome":"cancelled"}));

            reply(&mut peer, &req["id"], json!({"stopReason":"cancelled"})).await;
        }
    });
    ready.notified().await;
    let out = timeout(DEADLINE, client.prompt("s", text("work"), cancel, |_| {}))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.stop_reason, "cancelled");
    timeout(DEADLINE, task).await.unwrap().unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn cancel_after_reply_does_not_emit_stale_cancel_for_next_prompt() {
    let (client, mut peer) = connect(TransportConfig::default(), 256);
    let task = tokio::spawn(async move {
        let first = peer.recv().await.0;
        assert_eq!(first["method"], "session/prompt");
        reply(&mut peer, &first["id"], json!({"stopReason":"end_turn"})).await;

        let second = peer.recv().await.0;
        assert_eq!(
            second["method"], "session/prompt",
            "stale cancel arrived: {second}"
        );
        reply(&mut peer, &second["id"], json!({"stopReason":"end_turn"})).await;
    });
    let cancel = CancellationToken::new();
    let out = timeout(
        DEADLINE,
        client.prompt("s", text("first"), cancel.clone(), |_| {}),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(out.stop_reason, "end_turn");
    cancel.cancel();
    let out = timeout(
        DEADLINE,
        client.prompt("s", text("second"), CancellationToken::new(), |_| {}),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(out.stop_reason, "end_turn");
    timeout(DEADLINE, task).await.unwrap().unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn tool_updates_preserve_raw_diff_and_locations() {
    let (client, mut peer) = connect(TransportConfig::default(), 256);
    let call_raw = json!({
        "sessionUpdate":"tool_call",
        "toolCallId":"t1",
        "title":"edit",
        "status":"pending",
        "kind":"edit",
        "locations":[{"path":"a.rs","line":3}],
        "rawInput":{"path":"a.rs"}
    });
    let update_raw = json!({
        "sessionUpdate":"tool_call_update",
        "toolCallId":"t1",
        "status":"completed",
        "content":[{"type":"diff","path":"a.rs","oldText":"old","newText":"new"}],
        "rawOutput":{"changed":true}
    });
    let task = tokio::spawn({
        let (call_raw, update_raw) = (call_raw.clone(), update_raw.clone());
        async move {
            let req = peer.recv().await.0;
            for update in [call_raw, update_raw] {
                peer.send(json!({
                    "jsonrpc":"2.0", "method":"session/update",
                    "params":{"sessionId":"s", "update":update}
                }))
                .await;
            }
            reply(&mut peer, &req["id"], json!({"stopReason":"end_turn"})).await;
        }
    });
    let mut updates = Vec::new();
    timeout(
        DEADLINE,
        client.prompt("s", text("edit"), CancellationToken::new(), |u| {
            updates.push(u)
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(updates.len(), 2);
    assert!(matches!(&updates[0], SessionUpdate::ToolCall { raw, .. } if raw == &call_raw));
    assert!(matches!(&updates[1], SessionUpdate::ToolCallUpdate { raw, .. } if raw == &update_raw));
    timeout(DEADLINE, task).await.unwrap().unwrap();
    client.close().await.unwrap();
}
