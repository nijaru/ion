use super::*;
use serde_json::{Value, json};

#[test]
fn codex_route_requires_tls_off_loopback_even_without_a_static_key() {
    let wire: WireFormat = serde_json::from_value(json!("codex")).unwrap();
    assert_eq!(wire, WireFormat::CodexResponses);
    assert_eq!(serde_json::to_value(wire).unwrap(), "codex");
    for (base, path) in [
        (
            "https://chatgpt.com/backend-api/codex",
            "/backend-api/codex/responses",
        ),
        ("http://127.0.0.1", "/responses"),
    ] {
        let mut ep = endpoint(base, wire);
        ep.api_key = None;
        ep.validate().unwrap();
        let client = HttpClient::new(ep).unwrap();
        assert_eq!(client.url("gpt-5-codex").unwrap().path(), path);
    }
    let mut ep = endpoint("http://chatgpt.com/backend-api/codex", wire);
    ep.api_key = None;
    assert!(ep.validate().is_err());
}

#[test]
fn cannot_add_request_credentials_to_plain_http_lan_route() {
    let mut ep = endpoint("http://lan.example", WireFormat::Responses);
    ep.api_key = None;
    let client = HttpClient::new(ep).unwrap();
    let auth = RequestAuth {
        bearer: Some("fresh-token".into()),
        ..RequestAuth::default()
    };
    let err = runtime()
        .block_on(client.stream_with_auth(&request("openai"), &auth))
        .err()
        .unwrap();
    assert!(matches!(err, WireError::InvalidRequest(s) if s.contains("HTTPS")));
}

#[test]
fn sends_request_auth_and_redacts_http_and_sse_errors() {
    let token = "rotating-access-token";
    let account = "test-account-id";
    let msg = format!("session rejected Bearer {token} for {account}");
    let auth = RequestAuth {
        bearer: Some(token.into()),
        headers: vec![("chatgpt-account-id".into(), account.into())],
    };
    let rt = runtime();
    for (status, body) in [
        (
            "401 Unauthorized",
            json!({"error":{"message":msg}}).to_string(),
        ),
        ("403 Forbidden", msg.clone()),
        (
            "200 OK",
            format!(
                "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}}\n\ndata: {}\n\n",
                json!({
                    "type":"response.done", "response":{"status":"failed","error":{
                        "code":"invalid_api_key","message":msg
                    }}
                })
            ),
        ),
    ] {
        let Some(sock) = listener() else { return };
        let (mut url, join) = server(
            sock,
            format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        );
        url.set_path("/backend-api/codex");
        let mut ep = endpoint(url.as_str(), WireFormat::CodexResponses);
        ep.api_key = None;
        let client = HttpClient::new(ep).unwrap();
        let (headers, _) = client.request_headers(&auth).unwrap();
        assert!(headers[AUTHORIZATION].is_sensitive());
        assert!(headers["chatgpt-account-id"].is_sensitive());
        assert!(!headers["originator"].is_sensitive());
        assert!(!format!("{auth:?}").contains(token));
        let mut req = request("codex");
        req.session_id = Some("session-a".into());
        let err = rt.block_on(async {
            let res = client.stream_with_auth(&req, &auth).await;
            if status == "200 OK" {
                let mut rx = res.unwrap();
                assert_eq!(
                    rx.next().await.unwrap().unwrap(),
                    StreamEvent::TextDelta("hi".into())
                );
                rx.next().await.unwrap().unwrap_err()
            } else {
                res.err().unwrap()
            }
        });
        assert_eq!(err.is_unauthorized(), status.starts_with("401"));
        assert!(
            err.to_string()
                .contains("session rejected Bearer [redacted] for [redacted]"),
            "{err}"
        );
        assert!(!err.to_string().contains(token));
        assert!(!err.to_string().contains(account));

        let (hdr, body) = join.join().unwrap();
        let (line, hdr) = hdr.split_once("\r\n").unwrap();
        assert_eq!(line, "POST /backend-api/codex/responses HTTP/1.1");
        let bearer = format!("Bearer {token}");
        let ua = concat!("ion/", env!("CARGO_PKG_VERSION"));
        for (name, value) in [
            ("authorization", bearer.as_str()),
            ("chatgpt-account-id", account),
            ("openai-beta", "responses=experimental"),
            ("originator", "ion"),
            ("session-id", "session-a"),
            ("x-client-request-id", "session-a"),
            ("user-agent", ua),
        ] {
            let found: Vec<_> = hdr
                .lines()
                .filter_map(|s| s.split_once(": "))
                .filter_map(|(k, v)| k.eq_ignore_ascii_case(name).then_some(v))
                .collect();
            assert_eq!(found, [value], "{name}");
        }
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["instructions"], "instructions");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["store"], false);
        assert_eq!(body["prompt_cache_key"], "session-a");
    }
}
