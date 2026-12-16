use ion::proto::acp::client::PermissionPolicy::*;

use super::*;

async fn reply(peer: &mut Client, id: &Value, result: Value) {
    peer.send(json!({"jsonrpc":"2.0", "id":id, "result":result}))
        .await;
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
