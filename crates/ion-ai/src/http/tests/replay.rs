use super::*;
use crate::{Continuation, Message, Role, prefix_hash};
use serde_json::{Value, json};

fn send(sock: &TcpListener, req: &Request, output: Value) -> (Value, crate::Response) {
    send_auth(sock, req, &RequestAuth::default(), output)
}

fn send_auth(
    sock: &TcpListener,
    req: &Request,
    auth: &RequestAuth,
    output: Value,
) -> (Value, crate::Response) {
    let packet = json!({"type":"response.completed","response":{"output":output}});
    let data = format!("data: {packet}\n\n");
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
        data.len()
    );
    let (url, join) = server(sock.try_clone().unwrap(), reply);
    let client = HttpClient::new(endpoint(url.as_str(), WireFormat::Responses)).unwrap();
    let resp = runtime().block_on(async {
        let stream = client.stream_with_auth(req, auth).await.unwrap();
        pin_mut!(stream);
        while let Some(ev) = stream.next().await {
            if let StreamEvent::Done(resp) = ev.unwrap() {
                return resp;
            }
        }
        panic!("no response")
    });
    (serde_json::from_str(&join.join().unwrap().1).unwrap(), resp)
}

fn client_with(headers: &[(&str, &str)], declare: &[&str]) -> HttpClient {
    let mut ep = endpoint("https://example.test", WireFormat::Responses);
    ep.headers = headers
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect();
    let client = HttpClient::new(ep).unwrap();
    if declare.is_empty() {
        client
    } else {
        client.with_scope_headers(declare.to_vec()).unwrap()
    }
}

#[test]
fn declared_scope_headers_split_scope_undeclared_headers_do_not() {
    let a = client_with(&[("x-org", "one")], &["x-org"]).replay_scope(None);
    let b = client_with(&[("x-org", "two")], &["x-org"]).replay_scope(None);
    assert!(a.is_some());
    assert_ne!(a, b);
    assert_ne!(a, client_with(&[], &["x-org"]).replay_scope(None));
    // Undeclared headers must never fold into the partition.
    let c = client_with(&[("x-tenant", "one")], &[]).replay_scope(None);
    assert_eq!(
        c,
        client_with(&[("x-tenant", "two")], &[]).replay_scope(None)
    );
    // The default-declared account header still partitions as before.
    let acct = |v| client_with(&[("chatgpt-account-id", v)], &[]).replay_scope(None);
    assert_ne!(acct("a"), acct("b"));
    assert_eq!(
        acct("a"),
        client_with(&[("chatgpt-account-id", "a")], &["chatgpt-account-id"]).replay_scope(None)
    );
}

#[test]
fn scope_never_hashes_credentials() {
    let client = HttpClient::new(endpoint("https://example.test", WireFormat::Responses)).unwrap();
    for name in [
        "authorization",
        "proxy-authorization",
        "cookie",
        "x-api-key",
        "x-goog-api-key",
        "host",
        "content-length",
    ] {
        assert!(client.clone().with_scope_headers([name]).is_err(), "{name}");
    }
    let client = client.with_scope_headers(["x-org"]).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("x-org", HeaderValue::from_static("acct"));
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer one"));
    let one = client.scope(None, &headers);
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer two"));
    assert_eq!(one, client.scope(None, &headers));
}

#[test]
fn declared_scope_folding_is_canonical_and_injective() {
    let headers = vec![
        ("x-org".to_string(), "acme".to_string()),
        ("x-team".to_string(), "core".to_string()),
    ];
    let build = |declare: Vec<&str>| {
        let mut ep = endpoint("https://example.test", WireFormat::Responses);
        ep.headers = headers.clone();
        HttpClient::new(ep)
            .unwrap()
            .with_scope_headers(declare)
            .unwrap()
    };
    // Declaration order cannot change the partition.
    assert_eq!(
        build(vec!["x-org", "x-team"]).replay_scope(None),
        build(vec!["x-team", "x-org"]).replay_scope(None)
    );
    // Every declared dimension is independent, including absence.
    assert_ne!(
        client_with(&[("x-org", "same")], &["x-org", "x-team"]).replay_scope(None),
        client_with(&[("x-team", "same")], &["x-org", "x-team"]).replay_scope(None)
    );
    assert_ne!(
        client_with(&[("x-org", "same")], &["x-org", "x-team"]).replay_scope(None),
        client_with(
            &[("x-org", "same"), ("x-team", "same")],
            &["x-org", "x-team"]
        )
        .replay_scope(None)
    );
    // An explicit account folds with declared values without colliding with
    // either identity alone.
    let both = build(vec!["x-org", "x-team"]).replay_scope(Some("acct"));
    assert_ne!(both, build(vec!["x-org", "x-team"]).replay_scope(None));
    assert_ne!(
        both,
        client_with(&[("x-org", "acct")], &["x-org"]).replay_scope(None)
    );
    // Distinct value sets stay distinct under length-prefixed folding.
    let mut ep = endpoint("https://example.test", WireFormat::Responses);
    ep.headers = vec![
        ("x-org".into(), "core".into()),
        ("x-team".into(), "acme".into()),
    ];
    let swapped = HttpClient::new(ep)
        .unwrap()
        .with_scope_headers(["x-org", "x-team"])
        .unwrap();
    assert_ne!(
        build(vec!["x-org", "x-team"]).replay_scope(None),
        swapped.replay_scope(None)
    );
}

#[test]
fn filtering_private_replies_preserves_inline_change_positions() {
    use crate::{
        ContentPart, Effort, OpaqueSig, ReplayScope, ReplaySource, SettingsHistory, ToolPeriod,
        ToolSpec,
    };

    for (api, model) in [
        (WireFormat::Responses, "gpt-6.2-sol"),
        (WireFormat::Anthropic, "claude-opus-5-5"),
    ] {
        let mut req = request("same");
        req.model.model.0 = model.into();
        let target = ReplaySource {
            model: req.model.clone(),
            api: Some(api),
            scope: Some(ReplayScope::new("new", None)),
        };
        let private = ContentPart::Reasoning {
            text: "private reasoning".into(),
            sig: Some(OpaqueSig {
                provider: req.model.provider.clone(),
                payload: match api {
                    WireFormat::Responses => {
                        json!({"type":"reasoning","encrypted_content":"private blob"})
                    }
                    _ => json!("private signature"),
                },
            }),
            source: Some(ReplaySource {
                scope: Some(ReplayScope::new("old", None)),
                ..target.clone()
            }),
        };
        let text = |role, s: &str| Message {
            role,
            parts: vec![ContentPart::Text(s.into())],
        };
        req.messages.extend([
            Message {
                role: Role::Assistant,
                parts: vec![private],
            },
            text(Role::User, "next"),
            text(Role::Assistant, "visible"),
            text(Role::User, "last"),
        ]);
        req.settings_history = Some(SettingsHistory {
            systems: vec![(1, vec!["original".into()])],
            efforts: vec![(2, Some(Effort::Low))],
        });
        req.tools = ["base", "later"]
            .map(|name| ToolSpec {
                name: name.into(),
                description: String::new(),
                schema: json!({"type":"object"}),
            })
            .into();
        req.tool_history = Some(vec![ToolPeriod {
            through: 1,
            added: vec!["later".into()],
            ..Default::default()
        }]);
        let encode = match api {
            WireFormat::Responses => responses::encode_request,
            _ => anthropic::encode_request,
        };
        let filtered = req.for_transport(&target);
        let body = encode(&filtered).unwrap();
        assert!(!body.to_string().contains("private"));
        if api == WireFormat::Responses {
            let input = &body["input"];
            assert_eq!(input[2]["type"], "additional_tools");
            assert_eq!(input[3]["role"], "developer");
            assert_eq!(input[4]["content"][0]["text"], "next");
            assert_eq!(input[5]["content"][0]["text"], "visible");
            assert_eq!(input[6]["type"], "configuration_update");
        } else {
            let messages = &body["messages"];
            assert_eq!(messages[1]["content"][0]["type"], "tool_addition");
            assert_eq!(messages[1]["content"][1]["type"], "text");
            assert_eq!(messages[2]["content"][0]["text"], "visible");
            assert_eq!(messages[4]["output_config"]["effort"], "high");
        }
    }
}

#[test]
fn per_request_declared_headers_partition_streamed_replay() {
    let Some(sock) = listener() else {
        return;
    };
    let auth = |acct: &str| RequestAuth {
        headers: vec![("chatgpt-account-id".into(), acct.into())],
        ..RequestAuth::default()
    };
    let mut req = request("same");
    let (_, resp) = send_auth(
        &sock,
        &req,
        &auth("acct-a"),
        json!([
            {"type":"reasoning", "id":"rs_private", "encrypted_content":"private-blob", "summary":[]},
            {"type":"message","id":"msg_private","status":"completed","content":[{"type":"output_text","text":"visible answer"}]}
        ]),
    );
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    let (body, _) = send_auth(&sock, &req, &auth("acct-b"), json!([]));
    let body = body.to_string();
    assert!(!body.contains("private-blob"), "{body}");
    assert!(body.contains("visible answer"), "{body}");
    let (body, _) = send_auth(&sock, &req, &auth("acct-a"), json!([]));
    assert!(body.to_string().contains("private-blob"));
}

#[test]
fn http_scopes_native_items_and_stateful_prefixes_independently() {
    let (Some(a), Some(b)) = (listener(), listener()) else {
        return;
    };
    let mut req = request("same");
    let (_, resp) = send(
        &a,
        &req,
        json!([
            {"type":"reasoning", "id":"rs_private", "encrypted_content":"private-blob", "summary":[]},
            {"type":"message","id":"msg_private","status":"completed","content":[{"type":"output_text","text":"visible answer"}]},
            {"type":"function_call","id":"fc_private","call_id":"call_public","name":"lookup","arguments":"{}","status":"completed"}
        ]),
    );
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    for (sock, same) in [(&a, true), (&b, false)] {
        let (body, _) = send(sock, &req, json!([]));
        let body = body.to_string();
        for private in ["private-blob", "msg_private", "fc_private"] {
            assert_eq!(body.contains(private), same, "{body}");
        }
        assert!(body.contains("visible answer") && body.contains("call_public"));
    }
    // Even an all-public prefix has an endpoint-owned response ID.
    req.messages.pop();
    let url = format!("http://{}", a.local_addr().unwrap());
    let client = HttpClient::new(endpoint(&url, WireFormat::Responses)).unwrap();
    req.store_responses = true;
    req.continuation = Some(Continuation {
        scope: client.replay_scope(None),
        response_id: "previous".into(),
        prefix_len: req.messages.len(),
        prefix_hash: prefix_hash(&req),
    });
    for (sock, same) in [(&a, true), (&b, false)] {
        let (body, _) = send(sock, &req, json!([]));
        assert_eq!(body.get("previous_response_id").is_some(), same);
        assert_eq!(body["store"], same);
    }
}

#[test]
fn replay_partition_uses_resource_and_account_not_rotating_credentials() {
    let make = |base, key: &str| {
        HttpClient::new(Endpoint {
            api_key: Some(key.into()),
            ..endpoint(base, WireFormat::Responses)
        })
        .unwrap()
    };
    let a = make("https://example.test", "token-one").replay_scope(Some("acct-a"));
    assert!(a.is_some());
    assert_eq!(
        a,
        make("https://example.test/v1/#unused", "token-two").replay_scope(Some("acct-a"))
    );
    assert_ne!(
        a,
        make("https://example.test/v2", "token-one").replay_scope(Some("acct-a"))
    );
    assert_ne!(
        a,
        make("https://example.test", "token-one").replay_scope(Some("acct-b"))
    );
    assert_eq!(
        make("https://example.test?tenant=a", "token-one").replay_scope(None),
        None
    );
}
