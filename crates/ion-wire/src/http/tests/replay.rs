use super::*;
use crate::{Continuation, Message, Role, prefix_hash};
use serde_json::{Value, json};

fn send(sock: &TcpListener, req: &Request, output: Value) -> (Value, crate::Response) {
    let packet = json!({"type":"response.completed","response":{"output":output}});
    let data = format!("data: {packet}\n\n");
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
        data.len()
    );
    let (url, join) = server(sock.try_clone().unwrap(), reply);
    let client = HttpClient::new(endpoint(url.as_str(), WireFormat::Responses)).unwrap();
    let resp = runtime().block_on(async {
        let stream = client.stream(req).await.unwrap();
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
    req.continuation = Some(Continuation {
        scope: client.replay_scope(None),
        response_id: "previous".into(),
        prefix_len: req.messages.len(),
        prefix_hash: prefix_hash(&req),
        stateful: true,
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
