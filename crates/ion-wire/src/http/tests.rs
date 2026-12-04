use bytes::Bytes;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, UNIX_EPOCH},
};

use futures_util::{StreamExt, pin_mut, stream};

use super::{diagnostic::retry_after, *};
use reqwest::header::RETRY_AFTER;

mod hardening;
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
    let client = HttpClient::new(endpoint(
        "https://api.example/proxy/v9/",
        WireFormat::Responses,
    ))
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
            401 | 403 => assert!(matches!(err, WireError::Auth(s) if !s.contains("secret"))),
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
    let Some(sock) = listener() else { return };
    let url = format!("http://localhost:{}", sock.local_addr().unwrap().port());
    let join = thread::spawn(move || {
        let (mut conn, _) = sock.accept().unwrap();
        let body = concat!(
            "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        for _ in 0..2 {
            let (hdr, _) = read_request(&mut conn);
            assert!(hdr.starts_with("POST /v1/chat/completions HTTP/1.1"));
            write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n",
                body.len()
            )
            .unwrap();
            thread::sleep(Duration::from_millis(10));
            conn.write_all(b"0\r\n\r\n").unwrap();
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
