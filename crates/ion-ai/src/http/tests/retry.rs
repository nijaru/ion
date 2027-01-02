use super::*;
use serde_json::{Value, json};

const DONE: &str = "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n";

fn reply(status: &str, hdr: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn serve(sock: TcpListener, replies: Vec<String>) -> (String, thread::JoinHandle<Vec<Value>>) {
    let url = format!("http://{}", sock.local_addr().unwrap());
    let join = thread::spawn(move || {
        replies
            .into_iter()
            .map(|reply| {
                let (mut conn, _) = sock.accept().unwrap();
                let (_, body) = read_request(&mut conn);
                conn.write_all(reply.as_bytes()).unwrap();
                serde_json::from_str(&body).unwrap()
            })
            .collect()
    });
    (url, join)
}

#[test]
fn retries_transients_and_falls_back_with_full_input() {
    let mut req = request("openai");
    req.session_id = Some("session-a".into());
    req.cache_retention = crate::CacheRetention::Long;
    req.store_responses = true;
    req.continuation = Some(crate::Continuation {
        scope: None,
        response_id: "expired".into(),
        prefix_hash: crate::prefix_hash(&req),
        prefix_len: req.messages.len(),
    });
    req.messages.push(crate::Message {
        role: crate::Role::User,
        parts: vec![crate::ContentPart::Text("suffix".into())],
    });
    for stale in [
        reply(
            "404 Not Found",
            "",
            r#"{"error":{"code":"previous_response_not_found"}}"#,
        ),
        reply(
            "200 OK",
            "",
            "data: {\"type\":\"error\",\"code\":\"previous_response_not_found\"}\n\n",
        ),
    ] {
        let sock = listener();
        let (url, join) = serve(
            sock,
            vec![
                reply("503 Service Unavailable", "Retry-After: 0.001\r\n", "busy"),
                stale,
                reply(
                    "429 Too Many Requests",
                    "Retry-After-Ms: 0.5\r\n",
                    "try later",
                ),
                reply("200 OK", "", DONE),
            ],
        );
        let client = HttpClient::new(endpoint(&url, WireFormat::Responses)).unwrap();
        req.continuation.as_mut().unwrap().scope = client.replay_scope(None);
        runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(2), async {
                let rx = client.stream(Arc::new(req.clone())).await.unwrap();
                pin_mut!(rx);
                assert!(matches!(rx.next().await, Some(Ok(StreamEvent::Done(_)))));
                assert!(rx.next().await.is_none());
            })
            .await
            .unwrap();
        });
        let bodies = join.join().unwrap();
        assert_eq!(bodies[0], bodies[1]);
        assert_eq!(bodies[0]["previous_response_id"], "expired");
        assert_eq!(bodies[2], bodies[3]);
        assert!(bodies[2].get("previous_response_id").is_none());
        assert_eq!(bodies[2]["input"].as_array().unwrap().len(), 2);
        assert!(
            bodies
                .iter()
                .all(|body| body.get("prompt_cache_key").is_none()
                    && body.get("prompt_cache_retention").is_none())
        );
    }
}

#[test]
fn fallback_401_is_not_a_pre_stream_rejection() {
    let sock = listener();
    let mut req = request("openai");
    req.store_responses = true;
    req.continuation = Some(crate::Continuation {
        scope: None,
        response_id: "expired".into(),
        prefix_hash: crate::prefix_hash(&req),
        prefix_len: req.messages.len(),
    });
    let (url, join) = serve(
        sock,
        vec![
            reply(
                "200 OK",
                "",
                "data: {\"type\":\"error\",\"code\":\"previous_response_not_found\"}\n\n",
            ),
            reply("401 Unauthorized", "", "bad key"),
        ],
    );
    let client = HttpClient::new(endpoint(&url, WireFormat::Responses))
        .unwrap()
        .with_retry(HttpRetryConfig {
            max_retries: 0,
            ..HttpRetryConfig::default()
        });
    req.continuation.as_mut().unwrap().scope = client.replay_scope(None);
    runtime().block_on(async {
        let rx = client.stream(req.into()).await.unwrap();
        pin_mut!(rx);
        let err = rx.next().await.unwrap().unwrap_err();
        assert!(!err.is_unauthorized());
        assert!(matches!(err, WireError::Auth(_)));
    });
    assert_eq!(join.join().unwrap().len(), 2);
}

#[test]
fn respects_retry_budget_and_stops_on_terminal_errors() {
    for (status, hdr, body, retries, expected) in [
        (
            "503 Service Unavailable",
            "Retry-After-Ms: 0\r\n",
            "busy",
            2,
            Some(0),
        ),
        (
            "429 Too Many Requests",
            "Retry-After: 60.001\r\n",
            "later",
            0,
            Some(60_001),
        ),
        (
            "500 Internal Server Error",
            "X-Should-Retry: false\r\n",
            "busy",
            0,
            None,
        ),
        (
            "429 Too Many Requests",
            "X-Should-Retry: true\r\n",
            "GoUsageLimitError: secret",
            0,
            None,
        ),
        (
            "429 Too Many Requests",
            "X-Should-Retry: true\r\nRetry-After: 0\r\n",
            r#"{"error":{"code":"usage_not_included","type":"rate_limit_error","message":"try again later"}}"#,
            0,
            None,
        ),
        (
            "429 Too Many Requests",
            "Retry-After: 0\r\n",
            r#"{"error":{"type":"usage_limit_reached","message":"too many requests"}}"#,
            0,
            None,
        ),
        (
            "429 Too Many Requests",
            "Retry-After: 0\r\n",
            r#"{"error":{"code":"rate_limit_exceeded","message":"too many requests for this billing tier"}}"#,
            2,
            Some(0),
        ),
        (
            "503 Service Unavailable",
            "Retry-After: 0\r\n",
            r#"{"error":{"code":"insufficient_quota","type":"server_error"}}"#,
            0,
            None,
        ),
        (
            "429 Too Many Requests",
            "",
            r#"{"error":{"code":"rate_limit_exceeded","retry_after_ms":60001,"message":"try again in 0s"}}"#,
            0,
            Some(60_001),
        ),
        (
            "503 Service Unavailable",
            "Retry-After: 0\r\n",
            r#"{"error":{"retry_after":120}}"#,
            2,
            Some(0),
        ),
        (
            "429 Too Many Requests",
            "Retry-After: 0\r\n",
            r#"{"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"60.000001s"}]}}"#,
            0,
            Some(60_001),
        ),
        (
            "429 Too Many Requests",
            "Retry-After: 0\r\n",
            r#"{"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"RequestsPerDayPerProject"}]}]}}"#,
            0,
            None,
        ),
        ("413 Payload Too Large", "", "body too large", 0, None),
    ] {
        let sock = listener();
        let check = sock.try_clone().unwrap();
        let (url, join) = serve(sock, vec![reply(status, hdr, body); 1 + retries]);
        let client = HttpClient::new(endpoint(&url, WireFormat::Responses))
            .unwrap()
            .with_retry(HttpRetryConfig {
                max_retries: 2,
                ..HttpRetryConfig::default()
            });
        let err = runtime().block_on(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                client.stream(request("openai").into()),
            )
            .await
            .unwrap()
            .err()
            .unwrap()
        });
        assert_eq!(err.retry_after_ms(), expected);
        assert_eq!(err.is_retryable(), expected.is_some());
        assert!(!err.to_string().contains("secret"));
        assert_eq!(join.join().unwrap().len(), 1 + retries);
        check.set_nonblocking(true).unwrap();
        assert_eq!(
            check.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn error_request_ids_are_bounded_and_redacted() {
    let long = format!("{}secret-tail", "a".repeat(126));
    let clipped = format!("{}[redacted]", "a".repeat(126));
    for (hdr, id) in [
        (
            "X-Request-Id: req-1\r\nRequest-Id: other\r\n".into(),
            "req-1",
        ),
        (
            "X-Request-Id: bad\tid\r\nRequest-Id: req-2\r\n".into(),
            "req-2",
        ),
        ("OpenAI-Request-Id: req-secret\r\n".into(), "req-[redacted]"),
        (format!("CF-Ray: {long}\r\n"), clipped.as_str()),
    ] {
        let sock = listener();
        let (url, join) = server(sock, reply("400 Bad Request", &hdr, "denied"));
        let client = HttpClient::new(endpoint(url.as_str(), WireFormat::Responses)).unwrap();
        let err = runtime()
            .block_on(async { client.stream(request("openai").into()).await.err().unwrap() });
        assert_eq!(
            err,
            WireError::InvalidRequest(format!("HTTP 400 Bad Request: denied (request ID: {id})"))
        );
        join.join().unwrap();
    }
}

#[test]
fn unsupported_image_requests_are_sent_once() {
    for (status, msg) in [
        (
            "500 Internal Server Error",
            "image input is not supported - hint: provide the mmproj",
        ),
        ("400 Bad Request", "model does not support image"),
    ] {
        let sock = listener();
        let check = sock.try_clone().unwrap();
        let body = json!({"error":{"message":msg}}).to_string();
        let (url, join) = serve(sock, vec![reply(status, "X-Should-Retry: true\r\n", &body)]);
        let client = HttpClient::new(endpoint(&url, WireFormat::ChatCompletions)).unwrap();
        let mut req = request("openai");
        req.messages[0]
            .parts
            .push(crate::ContentPart::Image(crate::ImageData {
                media_type: "image/png".into(),
                data_b64: "AA==".into(),
            }));
        let err = runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(2), client.stream(req.into()))
                .await
                .unwrap()
                .err()
                .unwrap()
        });
        assert!(matches!(err, WireError::UnsupportedImage(s) if s.contains(msg)));
        assert_eq!(join.join().unwrap().len(), 1);
        check.set_nonblocking(true).unwrap();
        assert_eq!(
            check.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn classifies_a_long_body_and_redacts_across_the_display_window() {
    let sock = listener();
    let key = "test-credential";
    let body = format!(
        "diagnostic {}{key}{} insufficient_quota {}",
        "\n".repeat(4080),
        " ".repeat(5000),
        "x".repeat(20_000)
    );
    let (url, join) = serve(sock, vec![reply("429 Too Many Requests", "", &body)]);
    let mut ep = endpoint(&url, WireFormat::Responses);
    ep.api_key = Some(key.into());
    let client = HttpClient::new(ep).unwrap();
    let err =
        runtime().block_on(async { client.stream(request("openai").into()).await.err().unwrap() });
    assert!(matches!(err, WireError::InvalidRequest(s) if s.ends_with("diagnostic [redacted]")));
    join.join().unwrap();
}

#[test]
fn gemini_sends_native_xhigh_only_for_supported_models() {
    for (model, level) in [
        ("gemini-4-hydrogen", "XHIGH"),
        ("models/gemini-4-neon", "XHIGH"),
        ("gemini-4-hydrogen-custom", "HIGH"),
        ("gemini-4-carbon", "HIGH"),
    ] {
        let sock = listener();
        let body =
            json!({"candidates":[{"finishReason":"STOP","content":{"parts":[{"text":"ok"}]}}]});
        let (url, join) = serve(
            sock,
            vec![reply("200 OK", "", &format!("data: {body}\n\n"))],
        );
        let client = HttpClient::new(endpoint(&url, WireFormat::Gemini)).unwrap();
        let mut req = request("gemini");
        req.model.model.0 = model.into();
        req.effort = Some(crate::Effort::XHigh);
        runtime().block_on(async {
            let rx = client.stream(req.into()).await.unwrap();
            pin_mut!(rx);
            while let Some(event) = rx.next().await {
                event.unwrap();
            }
        });
        let sent = join.join().unwrap();
        assert_eq!(
            sent[0]["generationConfig"]["thinkingConfig"],
            json!({"thinkingLevel":level, "includeThoughts":true}),
            "{model}"
        );
    }
}

#[test]
fn gemini_model_selects_signature_validation_over_http() {
    let body = json!({"candidates":[{"finishReason":"STOP","content":{"parts":[
        {"thought":true,"text":"plan"},
        {"functionCall":{"id":"id","name":"run","args":{}}}
    ]}}]});
    for (model, legacy) in [("gemini-2.5-pro", true), ("gemini-3-pro-preview", false)] {
        let sock = listener();
        let (url, join) = serve(
            sock,
            vec![reply("200 OK", "", &format!("data: {body}\n\n"))],
        );
        let client = HttpClient::new(endpoint(&url, WireFormat::Gemini)).unwrap();
        let mut req = request("gemini");
        req.model.model.0 = model.into();
        runtime().block_on(async {
            let rx = client.stream(req.into()).await.unwrap();
            pin_mut!(rx);
            if legacy {
                assert!(matches!(rx.next().await, Some(Ok(StreamEvent::ReasoningDelta(_)))));
                assert!(matches!(rx.next().await, Some(Ok(StreamEvent::ToolCallDelta { .. }))));
                assert!(matches!(rx.next().await, Some(Ok(StreamEvent::Done(_)))));
            } else {
                assert!(matches!(rx.next().await, Some(Err(WireError::Protocol(s))) if s.contains("thoughtSignature")));
            }
            assert!(rx.next().await.is_none());
        });
        join.join().unwrap();
    }
}

#[test]
fn classifies_http_status_and_provider_hints() {
    runtime().block_on(async {
        for (code, text, hint, want) in [
            (408, "timeout", "", "transport"),
            (409, "", "", "transport"),
            (500, "", "", "transport"),
            (500, "context window exceeded", "true", "overflow"),
            (500, "service unavailable: context window exceeded", "", "transport"),
            (415, "vision is not supported", "", "image"),
            (422, "images are not supported", "", "image"),
            (501, "mmproj is required", "", "image"),
            (502, "", "", "transport"),
            (503, "", "", "transport"),
            (504, "", "", "transport"),
            (520, "", "", "transport"),
            (524, "", "", "transport"),
            (501, "", "true", "rate"),
            (529, "", "", "rate"),
            (502, "upstream overloaded", "", "rate"),
            (500, "server_busy", "", "rate"),
            (502, "at capacity", "", "rate"),
            (502, "too many requests", "", "rate"),
            (429, "too many tokens: token limit exceeded", "", "rate"),
            (429, r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"input token count exceeds maximum"}}"#, "", "overflow"),
            (429, r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"requests per minute exceeded"}}"#, "", "rate"),
            (429, "insufficient_quota", "", "invalid"),
            (429, "Please update billing", "", "invalid"),
            (429, "Quota exceeded", "", "invalid"),
            (429, "out of budget", "", "invalid"),
            (429, "usage_limit_reached", "", "invalid"),
            (429, "GoUsageLimitError", "", "invalid"),
            (429, "FreeUsageLimitError", "", "invalid"),
            (400, "bad parameters", "true", "invalid"),
            (400, "Number of tools exceeds the limit of 128", "", "invalid"),
            (400, "Number of images exceeds the limit of 5", "", "invalid"),
            (400, "Output token count exceeds the limit of 4096", "", "invalid"),
            (400, "prompt token count of X exceeds the limit of 100", "", "overflow"),
            (400, r#"{"error":{"code":"rate_limit_exceeded"}}"#, "", "rate"),
            (500, r#"{"error":{"code":"rate_limit_exceeded","retry_after_ms":5}}"#, "true", "rate"),
            (500, r#"{"code":"rate_limit_exceeded"}"#, "false", "invalid"),
            (401, r#"{"error":{"code":"rate_limit_exceeded"}}"#, "", "unauthorized"),
            (403, r#"{"error":{"code":"rate_limit_exceeded"}}"#, "", "auth"),
            (401, "bad key", "true", "unauthorized"),
            (403, "forbidden", "", "auth"),
            (503, r#"{"error":{"code":"invalid_api_key"}}"#, "true", "auth"),
            (404, "unknown model", "", "invalid"),
            (405, "", "", "invalid"),
            (422, "", "", "invalid"),
            (413, "", "", "overflow"),
            (413, r#"{"error":{"type":"request_too_large"}}"#, "", "overflow"),
            (413, "request body too large", "", "invalid"),
            (400, "Please reduce the length of the messages", "", "overflow"),
            (400, r#"{"error":{"code":"context_length_exceeded","message":"rate limit: too many tokens"}}"#, "", "overflow"),
            (503, "overloaded", "false", "invalid"),
            (503, "", "true", "rate"),
            (307, "", "true", "invalid"),
        ] {
            let mut resp = ::http::Response::builder().status(code);
            if !hint.is_empty() {
                resp = resp.header("x-should-retry", hint).header("retry-after", "1.5");
            }
            let resp = resp.body(text).unwrap().into();
            let err = status(resp, &Secrets::default(), Duration::from_secs(1)).await;
            let got = match err {
                WireError::RateLimit { .. } => "rate",
                WireError::Transport(_) => "transport",
                WireError::InvalidRequest(_) => "invalid",
                WireError::Auth(_) => "auth",
                WireError::Unauthorized(_) => "unauthorized",
                WireError::ContextOverflow(_) => "overflow",
                WireError::UnsupportedImage(_) => "image",
                _ => panic!("{err}"),
            };
            assert_eq!(got, want, "{code}: {text}");
            if want == "rate" && hint == "true" {
                assert_eq!(err.retry_after_ms(), Some(1500));
            }
        }
    });
}

#[test]
fn stops_before_local_backoff_exceeds_the_cap() {
    runtime().block_on(async {
        tokio::time::pause();
        let mut retries = super::super::retry::Retries::new(HttpRetryConfig {
            max_retries: 3,
            max_retry_delay_ms: 500,
        });
        let mut attempts = 0;
        let result = retries
            .send(
                &mut |_, _| {
                    attempts += 1;
                    std::future::ready(Err(WireError::Transport("busy".into())))
                },
                "http://127.0.0.1/".parse().unwrap(),
                Default::default(),
            )
            .await;
        assert!(matches!(result, Err(WireError::Transport(_))));
        assert_eq!(attempts, 2);
    });
}

#[test]
fn schedules_exponential_backoff_and_honors_server_delay() {
    runtime().block_on(async {
        tokio::time::pause();
        let start = tokio::time::Instant::now();
        let delays = [None, None, Some(7), None, None, None, None, Some(60_001)];
        let mut sent = Vec::new();
        let cfg = HttpRetryConfig {
            max_retries: 10,
            ..HttpRetryConfig::default()
        };
        let mut retries = super::super::retry::Retries::new(cfg);
        let res = retries
            .send(
                &mut |url, body| {
                    assert_eq!(url.as_str(), "http://127.0.0.1/");
                    assert_eq!(body.as_ref(), br#"{"input":"same request"}"#);
                    let hint = delays[sent.len()];
                    sent.push(start.elapsed().as_millis());
                    std::future::ready(Err(match hint {
                        Some(ms) => WireError::RateLimit {
                            retry_after_ms: Some(ms),
                            msg: "busy".into(),
                        },
                        None => WireError::Transport("busy".into()),
                    }))
                },
                Url::parse("http://127.0.0.1/").unwrap(),
                bytes::Bytes::from_static(br#"{"input":"same request"}"#),
            )
            .await;
        assert_eq!(sent.len(), 8);
        for (times, want) in sent.windows(2).zip([500, 1000, 7, 4000, 8000, 8000, 8000]) {
            assert!((want..=want + 1).contains(&(times[1] - times[0])));
        }
        assert_eq!(res.err().unwrap().retry_after_ms(), Some(60_001));
        assert_eq!(start.elapsed().as_millis(), sent[7]);
    });
}

#[test]
fn retains_classification_and_safely_redacts_a_capped_body() {
    let key = "test-credential";
    let body = format!(
        "diagnostic {}{key}{} insufficient_quota {}",
        "\n".repeat(4080),
        " ".repeat(5000),
        "x".repeat(20_000)
    );
    let resp = ::http::Response::builder()
        .status(429)
        .body(body)
        .unwrap()
        .into();
    let mut ep = endpoint("https://api.example", WireFormat::Responses);
    ep.api_key = Some(key.into());
    let err = runtime().block_on(status(resp, &Secrets::new(&ep), Duration::from_secs(1)));
    assert!(matches!(err, WireError::InvalidRequest(s) if s.ends_with("diagnostic [redacted]")));
}

#[test]
fn redacts_escaped_credentials_when_capped_json_cannot_be_parsed() {
    let key = r#"secret"with\escapes"#;
    let body = json!({"error":{"message":format!("{key} {}", "x".repeat(20_000))}}).to_string();
    let resp = ::http::Response::builder()
        .status(500)
        .body(body)
        .unwrap()
        .into();
    let mut ep = endpoint("https://api.example", WireFormat::Responses);
    ep.api_key = Some(key.into());
    let err = runtime().block_on(status(resp, &Secrets::new(&ep), Duration::from_secs(1)));
    assert!(
        matches!(err, WireError::Transport(s) if s.contains("[redacted]") && !s.contains("secret"))
    );
}
