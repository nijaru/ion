use super::*;
use crate::{Continuation, Message, prefix_hash};
use serde_json::{Value, json};

const MISSING: &str = r#"{"error":{"code":"previous_response_not_found","message":"expired"}}"#;
const DONE: &str = "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n";
const DELTA: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n";

fn reply(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn stateful_request(scope: Option<crate::ReplayScope>) -> Request {
    let mut req = request("openai");
    req.store_responses = true;
    req.continuation = Some(Continuation {
        scope,
        response_id: "previous".into(),
        prefix_hash: prefix_hash(&req),
        prefix_len: req.messages.len(),
    });
    req.messages.push(Message {
        role: crate::Role::User,
        parts: vec![crate::ContentPart::Text("suffix".into())],
    });
    req
}

#[test]
fn line_terminated_claude_stop_is_dispatched_at_eof() {
    let prefix = concat!(
        "data: {\"type\":\"message_start\",\"message\":{}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n"
    );
    let stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n";
    runtime().block_on(async {
        for tail in [stop, stop.trim_end(), ""] {
            let resp = ::http::Response::new(format!("{prefix}{tail}"));
            let mut rx = Incoming::new(
                resp.into(),
                WireFormat::Anthropic,
                ProviderId("anthropic".into()),
                "model",
                Secrets::default(),
                Duration::from_secs(1),
            );
            let ev = rx.next().await;
            if tail == stop {
                assert!(matches!(ev, Ok(Some(StreamEvent::Done(_)))));
                assert!(rx.next().await.unwrap().is_none());
            } else {
                assert!(matches!(ev, Err(WireError::TruncatedStream(_))));
            }
        }
    });
}

#[test]
fn partial_terminal_lines_are_discarded_at_eof() {
    let chat = concat!(
        "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]",
    );
    for (wire, raw) in [
        (WireFormat::ChatCompletions, chat),
        (WireFormat::Responses, DONE.trim_end()),
    ] {
        let sock = listener();
        let (url, join) = server(sock, reply("200 OK", raw));
        let client = HttpClient::new(endpoint(url.as_str(), wire)).unwrap();
        runtime().block_on(async {
            let rx = client.stream(request("openai").into()).await.unwrap();
            pin_mut!(rx);
            assert!(matches!(
                rx.next().await,
                Some(Err(WireError::TruncatedStream(_)))
            ));
            assert!(rx.next().await.is_none());
        });
        join.join().unwrap();
    }
}

#[test]
fn sse_invalid_request_context_errors_use_the_http_classification() {
    for msg in ["The prompt is too long.", "Context length exceeded"] {
        let sock = listener();
        let err = json!({"type":"error","error":{"type":"invalid_request_error","message":msg}});
        let (url, join) = server(sock, reply("200 OK", &format!("data: {err}\n\n")));
        let client = HttpClient::new(endpoint(url.as_str(), WireFormat::Responses)).unwrap();
        runtime().block_on(async {
            let rx = client.stream(request("openai").into()).await.unwrap();
            pin_mut!(rx);
            assert_eq!(
                rx.next().await,
                Some(Err(WireError::ContextOverflow(msg.into())))
            );
            assert!(rx.next().await.is_none());
        });
        join.join().unwrap();
    }
}

#[test]
fn provider_storage_requires_opt_in_even_with_a_valid_frozen_continuation() {
    use crate::{HttpProvider, ModelProvider};

    let (url, join) = server(listener(), reply("200 OK", DONE));
    let provider = HttpProvider::new(endpoint(url.as_str(), WireFormat::Responses)).unwrap();
    let req = Arc::new(stateful_request(provider.replay_scope()));
    assert!(
        responses::encode_request(&req)
            .unwrap()
            .get("previous_response_id")
            .is_some()
    );
    runtime().block_on(async {
        let mut rx = provider.stream(req.clone()).await.unwrap();
        assert!(matches!(rx.next().await, Some(Ok(StreamEvent::Done(_)))));
    });
    let (_, body) = join.join().unwrap();
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["store"], false);
    assert!(body.get("previous_response_id").is_none());
    assert_eq!(body["input"].as_array().unwrap().len(), 2);
    assert!(req.store_responses);
}

#[test]
fn stale_continuations_retry_with_full_input_for_http_and_early_sse_errors() {
    for (status, failure) in [
        ("400 Bad Request", MISSING.into()),
        ("200 OK", format!("data: {MISSING}\n\n")),
    ] {
        let sock = listener();
        let url = format!("http://{}", sock.local_addr().unwrap());
        let join = thread::spawn(move || {
            let mut bodies = Vec::new();
            for response in [reply(status, &failure), reply("200 OK", DONE)] {
                let (mut conn, _) = sock.accept().unwrap();
                let (_, body) = read_request(&mut conn);
                bodies.push(serde_json::from_str::<Value>(&body).unwrap());
                conn.write_all(response.as_bytes()).unwrap();
            }
            bodies
        });
        let client = HttpClient::new(endpoint(&url, WireFormat::Responses)).unwrap();
        runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(4), async {
                let rx = client
                    .stream(stateful_request(client.replay_scope(None)).into())
                    .await
                    .unwrap();
                pin_mut!(rx);
                assert!(matches!(rx.next().await, Some(Ok(StreamEvent::Done(_)))));
                assert!(rx.next().await.is_none());
            })
            .await
            .unwrap();
        });
        let bodies = join.join().unwrap();
        assert_eq!(bodies[0]["previous_response_id"], "previous");
        assert_eq!(bodies[0]["store"], true);
        assert_eq!(bodies[0]["input"].as_array().unwrap().len(), 1);
        assert!(bodies[1].get("previous_response_id").is_none());
        assert_eq!(bodies[1]["store"], true);
        assert_eq!(bodies[1]["input"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn stale_continuation_fails_without_a_retry_after_a_delta() {
    let sock = listener();
    let check = sock.try_clone().unwrap();
    let (url, join) = server(
        sock,
        reply("200 OK", &format!("{DELTA}data: {MISSING}\n\n")),
    );
    let client = HttpClient::new(endpoint(url.as_str(), WireFormat::Responses)).unwrap();
    runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(4), async {
            let req = Arc::new(stateful_request(client.replay_scope(None)));
            let frozen = Arc::downgrade(&req);
            let mut rx = client.stream(req).await.unwrap();
            assert!(frozen.upgrade().is_some());
            assert_eq!(
                rx.next().await,
                Some(Ok(StreamEvent::TextDelta("hi".into())))
            );
            assert!(frozen.upgrade().is_none());
            assert!(matches!(
                rx.next().await,
                Some(Err(WireError::PreviousResponseNotFound(_)))
            ));
            assert!(rx.next().await.is_none());
        })
        .await
        .unwrap();
    });
    join.join().unwrap();
    check.set_nonblocking(true).unwrap();
    assert_eq!(
        check.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn structured_http_overflow_beats_throttling_text() {
    let out = synthetic_response(
        400,
        json!({"error":{"code":"context_length_exceeded","message":"rate limit"}}).to_string(),
    )
    .await;
    assert!(matches!(out, Err(WireError::ContextOverflow(_))));
}

#[tokio::test]
async fn stream_errors_keep_the_redacted_upstream_request_id() {
    let mut ep = endpoint("http://localhost", WireFormat::Responses);
    ep.api_key = Some("fixture-secret".into());
    for (body, expected) in [
        (
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"fixture-secret\"}}}\n\n",
            "protocol error: [redacted]",
        ),
        ("data: broken\n\n", "protocol error:"),
        ("data: unfinished", "truncated stream:"),
    ] {
        let resp = ::http::Response::builder()
            .status(200)
            .header("x-request-id", "req-fixture-secret")
            .body(body)
            .unwrap();
        let mut rx = Incoming::new(
            resp.into(),
            ep.wire,
            ProviderId("openai".into()),
            "model",
            Secrets::new(&ep),
            Duration::from_secs(1),
        );
        let msg = rx.next().await.unwrap_err().to_string();
        assert!(msg.starts_with(expected), "{msg}");
        assert!(msg.ends_with(" (request ID: req-[redacted])"), "{msg}");
        assert!(!msg.contains("fixture-secret"));
    }
}

async fn synthetic_response(code: u16, body: String) -> Result<Incoming, WireError> {
    let resp = ::http::Response::builder().status(code).body(body).unwrap();
    if code == 200 {
        Ok(Incoming::new(
            resp.into(),
            WireFormat::Responses,
            ProviderId("openai".into()),
            "model",
            Secrets::default(),
            Duration::from_secs(1),
        ))
    } else {
        Err(status(resp.into(), &Secrets::default(), Duration::from_secs(1)).await)
    }
}

#[test]
fn synthetic_responses_cover_retry_boundaries_without_sockets() {
    for (first, fallback, outputs) in [
        ((400, MISSING.into()), Some((200, DONE)), vec!["done"]),
        (
            (200, format!("data: {MISSING}\n\n")),
            Some((200, DONE)),
            vec!["done"],
        ),
        (
            (200, format!("data: {MISSING}\n\n")),
            Some((400, MISSING)),
            vec!["missing"],
        ),
        (
            (200, format!("{DELTA}data: {MISSING}\n\n")),
            None,
            vec!["delta", "missing"],
        ),
        ((200, DONE.trim_end().into()), None, vec!["truncated"]),
    ] {
        let req = stateful_request(None);
        let first_body = responses::encode_request(&req).unwrap();
        let url = Url::parse("https://example.com/v1/responses").unwrap();
        let mut replies =
            std::iter::once(first).chain(fallback.map(|(code, body)| (code, body.into())));
        let mut bodies = Vec::new();
        runtime().block_on(async {
            let rx = exchange::stream(
                req.into(),
                url,
                first_body,
                HttpRetryConfig::default(),
                WireFormat::Responses,
                |_, body| {
                    bodies.push(serde_json::from_slice::<Value>(&body).unwrap());
                    let (code, reply) = replies.next().expect("unexpected extra attempt");
                    synthetic_response(code, reply)
                },
            )
            .await
            .unwrap();
            pin_mut!(rx);
            for want in outputs {
                let ev = rx.next().await.unwrap();
                assert_eq!(
                    match ev {
                        Ok(StreamEvent::Done(_)) => "done",
                        Ok(StreamEvent::TextDelta(s)) if s == "hi" => "delta",
                        Err(WireError::PreviousResponseNotFound(_)) => "missing",
                        Err(WireError::TruncatedStream(_)) => "truncated",
                        other => panic!("unexpected event: {other:?}"),
                    },
                    want
                );
            }
            assert!(rx.next().await.is_none());
        });
        assert!(replies.next().is_none());
        assert_eq!(bodies[0]["previous_response_id"], "previous");
        if let Some(full) = bodies.get(1) {
            assert!(full.get("previous_response_id").is_none());
            assert_eq!(full["input"].as_array().unwrap().len(), 2);
            assert_eq!(full["store"], true);
        }
    }
}

#[test]
fn synthetic_unsupported_images_do_not_retry() {
    for (code, msg) in [
        (
            500,
            "image input is not supported - hint: provide the mmproj",
        ),
        (400, "model does not support image"),
    ] {
        let req = request("openai");
        let mut n = 0;
        let err = runtime()
            .block_on(exchange::stream(
                req.into(),
                Url::parse("http://127.0.0.1").unwrap(),
                json!({}),
                HttpRetryConfig::default(),
                WireFormat::Responses,
                |_, _| {
                    n += 1;
                    assert_eq!(n, 1);
                    synthetic_response(code, json!({"error":{"message":msg}}).to_string())
                },
            ))
            .err()
            .unwrap();
        assert!(matches!(err, WireError::UnsupportedImage(s) if s.contains(msg)));
        assert_eq!(n, 1);
    }
}

#[test]
fn inline_image_error_is_classified_and_redacted() {
    let mut ep = endpoint("https://api.example", WireFormat::ChatCompletions);
    ep.api_key = Some("test-credential".into());
    let body = json!({"error":{"message":"model does not support image input: test-credential"}});
    let resp = ::http::Response::new(format!("data: {body}\n\n")).into();
    let mut rx = Incoming::new(
        resp,
        ep.wire,
        ProviderId("openai".into()),
        "model",
        Secrets::new(&ep),
        Duration::from_secs(1),
    );
    assert_eq!(
        runtime().block_on(rx.next()),
        Err(WireError::UnsupportedImage(
            "model does not support image input: [redacted]".into()
        ))
    );
}

#[test]
fn synthetic_invalid_request_sse_maps_context_overflow_without_sockets() {
    for msg in ["The prompt is too long.", "Context length exceeded"] {
        let err = json!({"type":"error","error":{"type":"invalid_request_error","message":msg}});
        runtime().block_on(async {
            let mut rx = synthetic_response(200, format!("data: {err}\n\n"))
                .await
                .unwrap();
            assert_eq!(rx.next().await, Err(WireError::ContextOverflow(msg.into())));
        });
    }
}

#[test]
fn clean_chat_eof_and_partial_done_are_distinct_without_sockets() {
    let stop = "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n";
    runtime().block_on(async {
        for tail in ["", "data: [DONE]"] {
            let resp = ::http::Response::new(format!("{stop}{tail}"));
            let mut rx = Incoming::new(
                resp.into(),
                WireFormat::ChatCompletions,
                ProviderId("openai".into()),
                "model",
                Secrets::default(),
                Duration::from_secs(1),
            );
            let ev = rx.next().await;
            if tail.is_empty() {
                assert!(matches!(ev, Ok(Some(StreamEvent::Done(_)))));
            } else {
                assert!(matches!(ev, Err(WireError::TruncatedStream(_))));
            }
        }
    });
}

#[test]
fn http_200_stream_errors_redact_the_key() {
    let key = "fixture-credential";
    runtime().block_on(async {
        for (msg, overflow) in [
            (format!("upstream returned {key}"), false),
            (format!("Context length exceeded for {key}"), true),
        ] {
            let error =
                json!({"type":"error","error":{"type":"invalid_request_error","message":msg}});
            let req = stateful_request(None);
            let body = responses::encode_request(&req).unwrap();
            let url = Url::parse("https://example.com/v1/responses").unwrap();
            let rx = exchange::stream(
                req.into(),
                url,
                body,
                HttpRetryConfig::default(),
                WireFormat::Responses,
                |_, _| {
                    let resp = ::http::Response::builder()
                        .status(200)
                        .body(format!("data: {error}\n\n"))
                        .unwrap();
                    std::future::ready(Ok(Incoming::new(
                        resp.into(),
                        WireFormat::Responses,
                        ProviderId("openai".into()),
                        "model",
                        Secrets::new(&Endpoint {
                            api_key: Some(key.into()),
                            ..endpoint("https://example.com", WireFormat::Responses)
                        }),
                        Duration::from_secs(1),
                    )))
                },
            )
            .await
            .unwrap();
            pin_mut!(rx);
            let err = rx.next().await.unwrap().unwrap_err();
            assert_eq!(matches!(err, WireError::ContextOverflow(_)), overflow);
            assert!(!err.to_string().contains(key));
            assert!(err.to_string().contains("[redacted]"));
        }
    });
}

#[test]
fn eof_during_multiline_sse_json_is_truncated_stream_and_stream_status_codes_match_http() {
    runtime().block_on(async {
        let resp = ::http::Response::builder()
            .status(200)
            .body("data: {\"choices\":[\n")
            .unwrap();
        let mut incoming = Incoming::new(
            resp.into(),
            WireFormat::ChatCompletions,
            ProviderId("openai".into()),
            "model",
            Secrets::new(&endpoint(
                "https://example.com",
                WireFormat::ChatCompletions,
            )),
            Duration::from_secs(1),
        );
        let err = incoming.next().await.unwrap_err();
        assert!(matches!(err, WireError::TruncatedStream(_)), "{err:?}");

        for code in [408u64, 409, 520, 524] {
            let body =
                format!("data: {{\"error\":{{\"code\":{code},\"message\":\"transient\"}}}}\n\n");
            let resp = ::http::Response::builder().status(200).body(body).unwrap();
            let mut incoming = Incoming::new(
                resp.into(),
                WireFormat::ChatCompletions,
                ProviderId("openai".into()),
                "model",
                Secrets::new(&endpoint(
                    "https://example.com",
                    WireFormat::ChatCompletions,
                )),
                Duration::from_secs(1),
            );
            let err = incoming.next().await.unwrap_err();
            assert!(matches!(err, WireError::Transport(_)), "{code}: {err:?}");
        }
    });
}
