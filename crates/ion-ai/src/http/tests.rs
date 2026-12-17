use bytes::Bytes;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, UNIX_EPOCH},
};

use futures_util::{StreamExt, pin_mut, stream};

use super::{diagnostic::retry_after, *};
use reqwest::header::{AUTHORIZATION, HeaderValue, RETRY_AFTER};

mod codex;
mod hardening;
mod replay;
mod retry;
mod review;

use crate::{ProviderId, StopReason, codec::tests::request};

fn endpoint(url: &str, wire: WireFormat) -> Endpoint {
    Endpoint {
        wire,
        base_url: Url::parse(url).unwrap(),
        api_key: Some("secret".into()),
        headers: Vec::new(),
        chat_token_field: None,
    }
}

#[test]
fn responses_tool_items_require_a_qualified_native_route() {
    let native =
        HttpClient::new(endpoint("https://api.openai.com/v1", WireFormat::Responses)).unwrap();
    let mut req = request("openai");
    req.model.model.0 = "gpt-6.2-sol".into();
    req.settings_history = Some(Default::default());
    req.tool_history = Some(vec![]);
    let auth = RequestAuth::default();
    assert!(native.transport_headers(&req, &auth).is_ok());
    let proxy =
        HttpClient::new(endpoint("https://proxy.example/v1", WireFormat::Responses)).unwrap();
    assert!(proxy.transport_headers(&req, &auth).is_err());
    req.model.model.0 = "gpt-6.3-astra".into();
    assert!(native.transport_headers(&req, &auth).is_ok());
    req.model.model.0 = "gpt-6.2-sol-custom".into();
    assert!(native.transport_headers(&req, &auth).is_err());
    req.settings_history = None;
    assert!(native.transport_headers(&req, &auth).is_err());
}

#[test]
fn responses_compact_sends_full_input_and_replays_every_returned_item() {
    use serde_json::{Value, json};
    let Some(sock) = listener() else { return };
    let output = json!([
        {"role":"user","content":"task"},
        {"type":"compaction","id":"c1","encrypted_content":"opaque"},
        {"type":"future","payload":{"z":1,"b":2}}
    ]);
    let reply = json!({"output":output}).to_string();
    let (url, join) = server(
        sock,
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
            reply.len()
        ),
    );
    let client = HttpClient::new(endpoint(url.as_str(), WireFormat::Responses)).unwrap();
    let native =
        HttpClient::new(endpoint("https://api.openai.com/v1", WireFormat::Responses)).unwrap();
    let mut req = request("openai");
    req.model.model.0 = "gpt-6.3-astra".into();
    assert!(native.supports_native_compaction(&req.model.model.0));
    assert!(!native.supports_native_compaction("gpt-6.3-astra-custom"));
    assert!(!client.supports_native_compaction(&req.model.model.0));
    let window = runtime().block_on(client.summarize(&req)).unwrap();
    let (headers, body) = join.join().unwrap();
    assert!(
        headers.starts_with("POST /v1/responses/compact "),
        "{headers}"
    );
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["input"],
        responses::encode_request(&req).unwrap()["input"]
    );
    for field in [
        "stream",
        "store",
        "max_output_tokens",
        "include",
        "previous_response_id",
    ] {
        assert!(body.get(field).is_none());
    }
    req.native_summary = Some(window);
    let mut checkpoint = req.messages[0].clone();
    checkpoint.parts = vec![
        crate::ContentPart::Text("Summary of earlier conversation:\nportable".into()),
        crate::ContentPart::Text("verify first".into()),
    ];
    req.messages.insert(0, checkpoint);
    let wire = responses::encode_request(&req).unwrap();
    let items = wire["input"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(&items[..3], output.as_array().unwrap());
    assert_eq!(items[3]["content"], "verify first");
    assert_eq!(items[4]["content"][0]["text"], "hello");
    assert_eq!(
        responses::encode_compact(&req).unwrap()["input"],
        wire["input"]
    );
    req.tools.clear();
    req.system.push("changed instructions".into());
    assert!(responses::encode_request(&req).is_err());
}

#[test]
fn native_summary_request_and_replay_are_scoped_and_preserve_evidence() {
    let Some(sock) = listener() else { return };
    let reply = r#"{"content":[{"type":"compaction","content":" Keep this. ","signature":"sig"}],"stop_reason":"compaction"}"#;
    let (url, join) = server(
        sock,
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
            reply.len()
        ),
    );
    let client = HttpClient::new(endpoint(url.as_str(), WireFormat::Anthropic)).unwrap();
    let native = HttpClient::new(endpoint(
        "https://api.anthropic.com/v1",
        WireFormat::Anthropic,
    ))
    .unwrap();
    let mut req = request("anthropic");
    req.model.model.0 = "claude-opus-5-5".into();
    assert!(native.supports_native_compaction(&req.model.model.0));
    assert!(!native.supports_native_compaction("claude-opus-5-5-proxy"));
    assert!(!client.supports_native_compaction(&req.model.model.0));
    let signed = runtime().block_on(client.summarize(&req)).unwrap();
    let (headers, body) = join.join().unwrap();
    assert!(headers.contains("compact-2026-09-04"));
    assert!(headers.contains("accept: application/json"));
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["compaction"]["type"], "summarize");
    assert_eq!(body["stream"], false);
    assert_eq!(
        body["messages"],
        anthropic::encode_request(&req).unwrap()["messages"]
    );
    req.messages[0].parts = vec![crate::ContentPart::Text(
        "Summary of earlier conversation:\n Keep this. \nrecorded edit".into(),
    )];
    req.native_summary = Some(signed);
    let (headers, _) = client
        .transport_headers(&req, &RequestAuth::default())
        .unwrap();
    assert!(
        headers["anthropic-beta"]
            .to_str()
            .unwrap()
            .contains("compact-2026-09-04")
    );
    let body = anthropic::encode_request(&req).unwrap();
    let parts = &body["messages"][0]["content"];
    assert_eq!(
        parts[0],
        serde_json::json!({"type":"compaction","content":" Keep this. ","signature":"sig"})
    );
    assert_eq!(parts[1]["text"], "\nrecorded edit");
    let foreign = req.for_transport(&crate::ReplaySource {
        model: req.model.clone(),
        api: Some(WireFormat::Anthropic),
        scope: native.replay_scope(None),
    });
    assert!(foreign.native_summary.is_none());
    assert_eq!(foreign.messages, req.messages);
}

#[test]
fn anthropic_betas_follow_independent_route_capabilities() {
    let client = |url| HttpClient::new(endpoint(url, WireFormat::Anthropic)).unwrap();
    let native = client("https://api.anthropic.com/v1");
    let mut req = request("anthropic");
    req.model.model.0 = "claude-opus-5-5".into();
    req.settings_history = Some(Default::default());
    let betas = |req: &Request| {
        let (headers, _) = native
            .transport_headers(req, &RequestAuth::default())
            .unwrap();
        headers
            .get_all("anthropic-beta")
            .iter()
            .cloned()
            .collect::<Vec<_>>()
    };
    let effort = "mid-conversation-output-config-2026-07-01";
    let tools = "inline-tools-2026-09-15";
    assert_eq!(betas(&req), [effort]);
    req.tool_history = Some(vec![]);
    assert_eq!(betas(&req), [format!("{tools},{effort}")]);
    let mut custom = endpoint("https://api.anthropic.com/v1", WireFormat::Anthropic);
    custom
        .headers
        .push(("anthropic-beta".into(), format!("custom-beta,{tools}")));
    let (merged, _) = HttpClient::new(custom)
        .unwrap()
        .transport_headers(&req, &RequestAuth::default())
        .unwrap();
    assert_eq!(
        merged
            .get_all("anthropic-beta")
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        [format!("custom-beta,{tools},{effort}")]
    );
    assert!(
        client("https://proxy.example/v1")
            .transport_headers(&req, &RequestAuth::default())
            .is_err()
    );
    req.model.model.0 = "claude-opus-5-20260723".into();
    assert_eq!(betas(&req), [format!("{tools},{effort}")]);
    req.model.model.0 = "claude-opus-4-8-20260501".into();
    assert_eq!(betas(&req), [tools]);
    req.model.model.0 = "claude-opus-5-5".into();
    req.effort = None;
    assert_eq!(betas(&req), [tools]);
}

#[test]
fn validates_urls_and_auth_for_each_format() {
    for base in [
        "http://evil.test",
        "http://localhost.evil.test",
        "http://127.0.0.2",
        "ftp://localhost",
        "https://name:pass@api.example",
    ] {
        assert!(matches!(
            HttpClient::new(endpoint(base, WireFormat::ChatCompletions)),
            Err(WireError::InvalidRequest(_))
        ));
    }
    for base in [
        "http://127.0.0.1:4444/",
        "http://localhost/",
        "http://[::1]/",
        "https://api.example",
    ] {
        for (wire, path, key, value) in [
            (
                WireFormat::Responses,
                "/v1/responses",
                "authorization",
                "Bearer secret",
            ),
            (
                WireFormat::ChatCompletions,
                "/v1/chat/completions",
                "authorization",
                "Bearer secret",
            ),
            (WireFormat::Anthropic, "/v1/messages", "x-api-key", "secret"),
            (
                WireFormat::Gemini,
                "/v1beta/models/model:streamGenerateContent",
                "x-goog-api-key",
                "secret",
            ),
        ] {
            let client = HttpClient::new(endpoint(base, wire)).unwrap();
            let url = client.url("models/model").unwrap();
            assert_eq!(url.path(), path);
            if wire == WireFormat::Gemini {
                assert_eq!(url.query(), Some("alt=sse"));
            }
            let h = &client.headers;
            assert_eq!(h[key], value);
            assert!(h[key].is_sensitive());
        }
    }
    let client = HttpClient::with_timeouts(
        endpoint("https://api.example/proxy/v9/", WireFormat::Responses),
        HttpTimeouts::default(),
    )
    .unwrap();
    assert_eq!(client.url("model").unwrap().path(), "/proxy/v9/responses");
}

#[test]
fn parses_both_retry_after_forms() {
    let mut h = HeaderMap::new();
    let now = UNIX_EPOCH + Duration::from_secs(784_111_770);
    h.insert(RETRY_AFTER, HeaderValue::from_static("2"));
    assert_eq!(retry_after(&h, now), Some(2_000));
    h.insert(
        RETRY_AFTER,
        HeaderValue::from_static("Sun, 06 Nov 1994 08:49:37 GMT"),
    );
    assert_eq!(retry_after(&h, now), Some(7_000));
    h.insert(RETRY_AFTER, HeaderValue::from_static("1.5"));
    assert_eq!(retry_after(&h, now), Some(1_500));
    h.insert("retry-after-ms", HeaderValue::from_static("15.5"));
    assert_eq!(retry_after(&h, now), Some(16));
    h.insert("retry-after-ms", HeaderValue::from_static("NaN"));
    assert_eq!(retry_after(&h, now), Some(1_500));
    h.insert("x-should-retry", HeaderValue::from_static("false"));
    assert_eq!(retry_after(&h, now), None);
}

fn listener() -> Option<TcpListener> {
    match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
        Ok(sock) => Some(sock),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("loopback unavailable: {err}");
            None
        }
        Err(err) => panic!("loopback bind failed: {err}"),
    }
}

fn server(sock: TcpListener, reply: String) -> (Url, thread::JoinHandle<(String, String)>) {
    let url = Url::parse(&format!("http://{}", sock.local_addr().unwrap())).unwrap();
    let join = thread::spawn(move || {
        let (mut conn, _) = sock.accept().unwrap();
        let req = read_request(&mut conn);
        conn.write_all(reply.as_bytes()).unwrap();
        req
    });
    (url, join)
}

fn read_request(conn: &mut TcpStream) -> (String, String) {
    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut rx = BufReader::new(conn);
    let mut hdr = String::new();
    let mut n = 0;
    loop {
        let mut line = String::new();
        assert_ne!(rx.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(s) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            n = s.trim().parse().unwrap();
        }
        hdr.push_str(&line);
    }
    let mut buf = vec![0; n];
    rx.read_exact(&mut buf).unwrap();
    (hdr, String::from_utf8(buf).unwrap())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn retries_builder_error_with_bundled_roots_and_keeps_http_settings() {
    let n = std::cell::Cell::new(0);
    let client = build_client(|b| {
        n.set(n.get() + 1);
        b.no_proxy()
            .timeout(Duration::from_secs(3))
            .user_agent("ion-fallback-test")
            .tls_backend_preconfigured(())
    })
    .unwrap();
    assert_eq!(n.get(), 2);

    let Some(sock) = listener() else { return };
    let (url, join) = server(
        sock,
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into(),
    );
    runtime().block_on(async {
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.text().await.unwrap(), "ok");
    });
    let (hdr, _) = join.join().unwrap();
    assert!(hdr.starts_with("GET / HTTP/1.1"));
    assert!(hdr.contains("user-agent: ion-fallback-test"));
}

#[test]
fn transport_error_keeps_causes_and_redacts_credentials() {
    #[derive(Debug, thiserror::Error)]
    #[error("upstream failed: {0}")]
    struct Cause(#[source] std::io::Error);

    let ep = endpoint("https://api.example", WireFormat::Responses);
    let err = Cause(std::io::Error::other(
        "could not read CA store for secret via https://user:pass@proxy.example/?key=private",
    ));
    let body = reqwest::Body::wrap_stream(stream::iter([Err::<Bytes, _>(err)]));
    let mut resp = reqwest::Response::from(::http::Response::new(body));
    let err = runtime().block_on(resp.chunk()).unwrap_err();
    let msg = Secrets::new(&ep).error(transport(err)).to_string();
    assert_eq!(msg.matches("could not read CA store").count(), 1, "{msg}");
    assert!(msg.contains("upstream failed: could not read CA store for [redacted]"));
    assert!(!msg.contains("secret"));
    assert!(!msg.contains("user:pass"));
    assert!(!msg.contains("proxy.example"));
    assert!(!msg.contains("private"));
}

#[test]
fn transport_error_omits_attached_request_url() {
    let client = build_client(reqwest::ClientBuilder::no_proxy).unwrap();
    let err = runtime()
        .block_on(
            client
                .get("ftp://user:pass@example.test/?key=private")
                .send(),
        )
        .unwrap_err();
    assert!(err.url().is_some());
    let msg = format_transport_error(err);
    assert!(msg.contains("URL scheme"), "{msg}");
    assert!(!msg.contains("example.test"));
    assert!(!msg.contains("user:pass"));
    assert!(!msg.contains("private"));
}

#[test]
fn refuses_redirect_without_forwarding_headers() {
    let (Some(target), Some(sock)) = (listener(), listener()) else {
        return;
    };
    target.set_nonblocking(true).unwrap();
    let (url, join) = server(
        sock,
        format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            target.local_addr().unwrap(),
        ),
    );
    let ep = endpoint(url.as_str(), WireFormat::ChatCompletions);
    let client = HttpClient::new(ep).unwrap();
    let req = request("openai");
    let rt = runtime();
    rt.block_on(async {
        assert!(matches!(client.stream(&req).await, Err(WireError::InvalidRequest(s)) if s.contains("redirect refused")));
    });
    let (hdr, _) = join.join().unwrap();
    assert!(
        hdr.to_ascii_lowercase()
            .contains("authorization: bearer secret")
    );
    assert_eq!(
        target.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn streams_sse_through_the_http_entry_point() {
    let Some(sock) = listener() else { return };
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi 🦀\"}}]}\r\n\r\n",
        "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let (url, join) = server(
        sock,
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len(),
        ),
    );
    let mut ep = endpoint(url.as_str(), WireFormat::ChatCompletions);
    ep.chat_token_field = Some("max_tokens".into());
    let client = HttpClient::new(ep).unwrap();
    let rt = runtime();
    rt.block_on(async {
        let rx = client.stream(&request("openai")).await.unwrap();
        pin_mut!(rx);
        assert_eq!(
            rx.next().await.unwrap().unwrap(),
            StreamEvent::TextDelta("hi 🦀".into())
        );
        let ev = rx.next().await.unwrap().unwrap();
        assert!(matches!(ev, StreamEvent::Done(r) if r.stop == StopReason::EndTurn));
        assert!(rx.next().await.is_none());
    });
    let (hdr, body) = join.join().unwrap();
    assert!(hdr.starts_with("POST /v1/chat/completions HTTP/1.1"));
    let val: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(val["max_tokens"], 100);
}

#[test]
fn maps_http_errors_with_bounded_diagnostics() {
    let rt = runtime();
    for (status, hdr, body) in [
        (401, "", "bad key secret".into()),
        (403, "", "forbidden".into()),
        (413, "", "request too large".into()),
        (413, "", "prompt is too long".into()),
        (429, "Retry-After: 2\r\n", "x".repeat(8000)),
        (
            400,
            "",
            r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#.into(),
        ),
    ] {
        let overflow = body.contains("prompt") || status == 400;
        let mut resp = ::http::Response::builder().status(status);
        if let Some((k, v)) = hdr.trim().split_once(": ") {
            resp = resp.header(k, v);
        }
        let resp = reqwest::Response::from(resp.body(body).unwrap());
        let ep = endpoint("https://api.example", WireFormat::Responses);
        let err = rt.block_on(super::status(
            resp,
            &Secrets::new(&ep),
            Duration::from_secs(1),
        ));
        match status {
            401 => assert!(matches!(err, WireError::Unauthorized(s) if !s.contains("secret"))),
            403 => assert!(matches!(err, WireError::Auth(s) if !s.contains("secret"))),
            429 => assert!(
                matches!(err, WireError::RateLimit { retry_after_ms: Some(2000), msg } if msg.len() < 600)
            ),
            400 | 413 if overflow => assert!(matches!(err, WireError::ContextOverflow(_))),
            413 => assert!(matches!(err, WireError::InvalidRequest(_))),
            _ => unreachable!(),
        }
    }
}

#[test]
fn refuses_redirect_response_and_remote_plain_http() {
    let rt = runtime();
    let resp = ::http::Response::builder()
        .status(307)
        .header("location", "https://other.example")
        .body("")
        .unwrap();
    let err = rt.block_on(status(
        resp.into(),
        &Secrets::default(),
        Duration::from_secs(1),
    ));
    assert!(matches!(err, WireError::InvalidRequest(s) if s.contains("redirect refused")));

    let ep = endpoint("http://remote.example", WireFormat::Responses);
    assert!(matches!(
        HttpClient::new(ep),
        Err(WireError::InvalidRequest(_))
    ));
}

#[test]
fn decodes_split_http_body_without_sockets() {
    let data = r#"event: response.output_text.delta
data: {"delta":"héllo 🦀"}

data: {"type":"response.completed","response":{"id":"r"}}

"#;
    let chunks = data
        .as_bytes()
        .iter()
        .map(|b| Ok::<_, std::io::Error>(Bytes::copy_from_slice(&[*b])));
    let body = reqwest::Body::wrap_stream(stream::iter(chunks));
    let resp = ::http::Response::builder().body(body).unwrap();
    let mut rx = Incoming::new(
        resp.into(),
        WireFormat::Responses,
        ProviderId("openai".into()),
        "model",
        Secrets::default(),
        Duration::from_secs(1),
    );
    runtime().block_on(async {
        assert_eq!(rx.next().await.unwrap(), Some(StreamEvent::TextDelta("héllo 🦀".into())));
        let ev = rx.next().await.unwrap();
        assert!(matches!(ev, Some(StreamEvent::Done(r))
            if r.stop == StopReason::EndTurn && r.parts == [crate::ContentPart::Text("héllo 🦀".into())]));
        assert!(rx.next().await.unwrap().is_none());
    });
}

#[test]
fn rejects_reserved_and_duplicate_custom_headers() {
    let mut ep = endpoint("https://api.example", WireFormat::Responses);
    ep.api_key = None;
    for name in [
        "Host",
        "Content-Length",
        "Transfer-Encoding",
        "Connection",
        "Accept",
        "Anthropic-Version",
    ] {
        ep.headers = vec![(name.into(), "value".into())];
        assert!(matches!(
            HttpClient::new(ep.clone()),
            Err(WireError::InvalidRequest(_))
        ));
    }
    ep.headers = vec![("X-Test".into(), "value".into())];
    let client = HttpClient::new(ep.clone()).unwrap();
    assert_eq!(client.headers["x-test"], "value");
    ep.headers.push(("x-test".into(), "other".into()));
    assert!(matches!(
        HttpClient::new(ep),
        Err(WireError::InvalidRequest(_))
    ));
}

#[test]
fn reuses_the_connection_for_a_second_stream() {
    two_streams(false);
}

#[test]
fn reconnects_when_sse_body_does_not_reach_eof_in_time() {
    two_streams(true);
}

fn reply_chunked(conn: &mut TcpStream, eof: bool) {
    let (hdr, _) = read_request(conn);
    assert!(hdr.starts_with("POST /v1/chat/completions HTTP/1.1"));
    let body = concat!(
        "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let end = if eof { "0\r\n\r\n" } else { "" };
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n{end}",
        body.len()
    );
    conn.write_all(reply.as_bytes()).unwrap();
}

fn two_streams(delay_eof: bool) {
    let Some(sock) = listener() else { return };
    let url = format!("http://{}", sock.local_addr().unwrap());
    let join = thread::spawn(move || {
        let (mut conn, _) = sock.accept().unwrap();
        reply_chunked(&mut conn, !delay_eof);
        if delay_eof {
            // Keep the first body open until a new connection proves the drain was abandoned.
            let (mut next, _) = sock.accept().unwrap();
            reply_chunked(&mut next, true);
        } else {
            reply_chunked(&mut conn, true);
        }
    });
    let client = HttpClient::new(endpoint(&url, WireFormat::ChatCompletions)).unwrap();
    runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(4), async {
            for _ in 0..2 {
                let rx = client.stream(&request("openai")).await.unwrap();
                pin_mut!(rx);
                assert!(matches!(
                    rx.next().await.unwrap().unwrap(),
                    StreamEvent::Done(_)
                ));
                assert!(rx.next().await.is_none());
            }
        })
        .await
        .unwrap();
    });
    join.join().unwrap();
}
