use ion_proto::acp::client::PermissionPolicy::*;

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
        let task =
            tokio::spawn(async move {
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
                    peer.send(
                        json!({"jsonrpc":"2.0", "id":id, "method":method, "params":{"options":[
                            {"optionId":"invalid"},
                            {"kind":"reject_always", "optionId":"reject-sticky"},
                            {"kind":"allow_once", "optionId":"allow"},
                            {"kind":"reject_once", "optionId":"reject"},
                        ]}}),
                    )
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
                    peer.send(json!({"jsonrpc":"2.0", "method":"session/update", "params":{
                    "sessionId":session, "update":{"sessionUpdate":"future_update","detail":42}
                }})).await;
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
