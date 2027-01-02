use serde_json::json;

use super::*;

fn timeouts() -> HttpTimeouts {
    HttpTimeouts {
        headers: Duration::from_millis(40),
        diagnostic: Duration::from_millis(40),
        sse_idle: Some(Duration::from_millis(40)),
        ..HttpTimeouts::default()
    }
}

fn incoming(body: reqwest::Body) -> Incoming {
    Incoming::new(
        ::http::Response::new(body).into(),
        WireFormat::Responses,
        ProviderId("openai".into()),
        "model",
        Secrets::default(),
        HttpTimeouts::default().sse_idle,
    )
}

#[tokio::test(start_paused = true)]
async fn default_stream_waits_fifteen_minutes_with_or_without_comments() {
    for intervals in [1, 90] {
        let requests = std::cell::Cell::new(0);
        let rx = exchange::stream(
            request("openai").into(),
            Url::parse("https://example.com/v1/responses").unwrap(),
            json!({}),
            HttpRetryConfig::default(),
            WireFormat::Responses,
            |_, _| {
                requests.set(requests.get() + 1);
                let chunks = stream::iter(1..=intervals).then(move |i| async move {
                    tokio::time::sleep(Duration::from_secs(900 / intervals)).await;
                    let data = if i == intervals {
                        "data: {\"type\":\"response.completed\",\"response\":{}}\n\n"
                    } else {
                        ": heartbeat\n\n"
                    };
                    Ok::<_, std::io::Error>(Bytes::from_static(data.as_bytes()))
                });
                std::future::ready(Ok(incoming(reqwest::Body::wrap_stream(chunks))))
            },
        )
        .await
        .unwrap();
        pin_mut!(rx);
        assert!(matches!(rx.next().await, Some(Ok(StreamEvent::Done(_)))));
        assert_eq!(requests.get(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn cancellation_wins_against_silence_and_always_ready_ignored_frames() {
    for body in [
        reqwest::Body::wrap_stream(stream::pending::<std::io::Result<Bytes>>()),
        reqwest::Body::wrap_stream(
            stream::repeat_with(|| {
                Ok::<_, std::io::Error>(Bytes::from_static(b"data: {\"type\":\"unknown\"}\n\n"))
            })
            .take(100_000),
        ),
    ] {
        let mut rx = incoming(body);
        let task = tokio::spawn(async move { rx.next().await });
        tokio::task::yield_now().await;
        task.abort();
        let result = tokio::time::timeout(Duration::from_millis(10), task)
            .await
            .unwrap();
        assert!(result.unwrap_err().is_cancelled());
    }
}

#[tokio::test(start_paused = true)]
async fn compaction_has_its_own_chunk_watchdog() {
    for compact_body in [None, Some(Duration::from_secs(120))] {
        let client = HttpClient::with_timeouts(
            endpoint("https://example.com", WireFormat::Responses),
            HttpTimeouts {
                compact_body,
                ..timeouts()
            },
        )
        .unwrap();
        let chunks = stream::iter(["{", "}"]).then(|data| async move {
            tokio::time::sleep(Duration::from_secs(121)).await;
            Ok::<_, std::io::Error>(Bytes::from_static(data.as_bytes()))
        });
        let resp = ::http::Response::new(reqwest::Body::wrap_stream(chunks));
        let result = client.compact_body(resp.into()).await;
        if compact_body.is_some() {
            assert!(matches!(result, Err(WireError::RequestTimeout(_))));
        } else {
            assert_eq!(result.unwrap(), b"{}");
        }
    }
}

#[test]
fn keyless_plain_http_and_custom_auth_follow_endpoint_policy() {
    let mut ep = endpoint("http://desktop:8080/v1", WireFormat::ChatCompletions);
    assert!(ep.validate().is_err());
    assert!(HttpClient::new(ep.clone()).is_err());
    ep.api_key = None;
    ep.validate().unwrap();
    HttpClient::new(ep.clone()).unwrap();

    for name in ["Authorization", "x-api-key", "X-Goog-Api-Key"] {
        let mut ep = ep.clone();
        ep.headers = vec![(name.into(), "custom-token".into())];
        assert!(ep.validate().is_err());
        assert!(HttpClient::new(ep.clone()).is_err());
        for url in ["https://desktop:8080/v1", "http://localhost:8080/v1"] {
            ep.base_url = Url::parse(url).unwrap();
            let client = HttpClient::new(ep.clone()).unwrap();
            assert_eq!(client.headers[name], "custom-token");
            assert!(client.headers[name].is_sensitive());
        }
    }
    for url in ["http://user@desktop/v1", "https://:pass@desktop/v1"] {
        ep.base_url = Url::parse(url).unwrap();
        assert!(ep.validate().is_err());
    }
}

#[tokio::test]
async fn stalled_response_headers_send_exactly_one_post() {
    let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", sock.local_addr().unwrap());
    let client = HttpClient::with_timeouts(
        endpoint(&url, WireFormat::Responses),
        HttpTimeouts {
            headers: Duration::from_secs(60),
            ..timeouts()
        },
    )
    .unwrap();
    let task =
        tokio::spawn(async move { client.stream(request("openai").into()).await.err().unwrap() });
    let (conn, _) = tokio::time::timeout(Duration::from_secs(5), sock.accept())
        .await
        .unwrap()
        .unwrap();
    let _conn = tokio::task::spawn_blocking(move || {
        let mut conn = conn.into_std().unwrap();
        conn.set_nonblocking(false).unwrap();
        assert!(read_request(&mut conn).0.starts_with("POST "));
        conn
    })
    .await
    .unwrap();
    // Advance only after the server has received the complete request.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    let err = task.await.unwrap();
    assert_eq!(
        sock.into_std().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(!err.is_retryable());
    assert!(matches!(err, WireError::RequestTimeout(s) if s.contains("headers timed out")));
}

#[test]
fn stalled_diagnostics_and_comment_only_streams_time_out() {
    runtime().block_on(async {
        tokio::time::pause();
        let chunks = stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
            b"provider said",
        ))])
        .chain(stream::pending());
        let resp = ::http::Response::builder()
            .status(502)
            .body(reqwest::Body::wrap_stream(chunks))
            .unwrap();
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            status(resp.into(), &Secrets::default(), timeouts().diagnostic),
        )
        .await
        .unwrap();
        assert!(
            matches!(err, WireError::Transport(s) if s == "HTTP 502 Bad Gateway: provider said")
        );

        let chunks = stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_millis(2)).await;
            Some((
                Ok::<_, std::io::Error>(Bytes::from_static(b": keep-alive\n\n")),
                (),
            ))
        });
        let resp = ::http::Response::new(reqwest::Body::wrap_stream(chunks));
        let mut rx = Incoming::new(
            resp.into(),
            WireFormat::Responses,
            ProviderId("openai".into()),
            "model",
            Secrets::default(),
            timeouts().sse_idle,
        );
        let start = tokio::time::Instant::now();
        let err = tokio::time::timeout(Duration::from_secs(1), rx.next())
            .await
            .unwrap()
            .unwrap_err();
        // Tokio may round the deadline up to the next timer tick.
        assert!((40..=41).contains(&start.elapsed().as_millis()));
        assert!(matches!(err, WireError::RequestTimeout(s) if s.contains("without progress")));
    });
}

#[test]
fn repeated_chat_tool_metadata_does_not_keep_a_stalled_stream_alive() {
    runtime().block_on(async {
        let chunks = stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_millis(2)).await;
            let frame = b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"a\",\"function\":{\"name\":\"read\"}}]}}]}\n\n";
            Some((Ok::<_, std::io::Error>(Bytes::from_static(frame)), ()))
        });
        let resp = ::http::Response::new(reqwest::Body::wrap_stream(chunks));
        let mut rx = Incoming::new(
            resp.into(),
            WireFormat::ChatCompletions,
            ProviderId("local".into()),
            "model",
            Secrets::default(),
            timeouts().sse_idle,
        );
        assert!(matches!(rx.next().await.unwrap(), Some(StreamEvent::ToolCallDelta { .. })));
        let err = tokio::time::timeout(Duration::from_secs(1), rx.next()).await.unwrap().unwrap_err();
        assert!(matches!(err, WireError::RequestTimeout(s) if s.contains("without progress")));
    });
}

#[test]
fn redacts_all_needles_before_shortening_http_and_sse_errors() {
    let ep = Endpoint {
        api_key: Some("api-token-secret".into()),
        headers: vec![
            ("x-custom".into(), "custom-token-secret".into()),
            ("x-other".into(), "other-token-secret".into()),
        ],
        ..endpoint(
            "https://desktop?token=query%20token%20secret",
            WireFormat::Responses,
        )
    };
    let secrets = Secrets::new(&ep);
    runtime().block_on(async {
        for secret in [
            "api-token-secret",
            "custom-token-secret",
            "other-token-secret",
            "query token secret",
            "query%20token%20secret",
            "query+token+secret",
        ] {
            for n in [2, 506] {
                let msg = format!("{}{secret} then more", "z".repeat(n));
                let error = json!({"error":{"message":msg}});
                let resp = ::http::Response::builder()
                    .status(400)
                    .body(error.to_string())
                    .unwrap();
                assert_redacted(
                    status(resp.into(), &secrets, Duration::from_secs(1)).await,
                    secret,
                    n,
                );

                let resp = ::http::Response::new(format!("data: {error}\n\n"));
                let mut rx = Incoming::new(
                    resp.into(),
                    WireFormat::Responses,
                    ProviderId("openai".into()),
                    "model",
                    secrets.clone(),
                    None,
                );
                assert_redacted(rx.next().await.unwrap_err(), secret, n);
            }
        }
    });
}

fn assert_redacted(err: WireError, secret: &str, n: usize) {
    let msg = err.to_string();
    assert!(!msg.contains(&secret[..6]), "{msg}");
    if n == 2 {
        assert!(msg.contains("zz[redacted] then more"), "{msg}");
    }
}

#[test]
fn gemini_http_done_includes_trailing_usage() {
    let data = concat!(
        "data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n",
        "data: {\"usageMetadata\":{\"promptTokenCount\":11,\"candidatesTokenCount\":2}}\n\n",
    );
    let mut rx = Incoming::new(
        ::http::Response::new(data).into(),
        WireFormat::Gemini,
        ProviderId("gemini".into()),
        "model",
        Secrets::default(),
        None,
    );
    runtime().block_on(async {
        let Some(StreamEvent::Done(resp)) = rx.next().await.unwrap() else {
            panic!("expected Done");
        };
        assert_eq!(resp.usage.unwrap().input, 11);
        assert_eq!(resp.usage.unwrap().output, 2);
        assert_eq!(rx.next().await.unwrap(), None);
    });
}

#[test]
fn buffered_heartbeats_yield_before_consuming_the_entire_body() {
    runtime().block_on(async {
        let body = ": keep-alive\n\n".repeat(100_000);
        let resp = ::http::Response::new(reqwest::Body::from(body));
        let mut rx = Incoming::new(
            resp.into(),
            WireFormat::Responses,
            ProviderId("openai".into()),
            "model",
            Secrets::default(),
            None,
        );
        tokio::spawn(async move {
            tokio::select! {
                biased;
                result = rx.next() => panic!("read through EOF before yielding: {result:?}"),
                () = std::future::ready(()) => {}
            }
        })
        .await
        .unwrap();
    });
}

#[tokio::test(start_paused = true)]
async fn only_nonempty_chat_details_refresh_idle_without_emitting_text() {
    for data in ["opaque", ""] {
        let detail = json!({"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","data":data}]}}]});
        let frames = [
            format!("data: {detail}\n\n"),
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                .into(),
        ];
        let chunks = stream::iter(frames).then(|frame| async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            Ok::<_, std::io::Error>(Bytes::from(frame))
        });
        let resp = ::http::Response::new(reqwest::Body::wrap_stream(chunks));
        let mut rx = Incoming::new(
            resp.into(),
            WireFormat::ChatCompletions,
            ProviderId("openrouter".into()),
            "model",
            Secrets::default(),
            timeouts().sse_idle,
        );
        if data.is_empty() {
            assert!(matches!(rx.next().await, Err(WireError::RequestTimeout(_))));
        } else {
            assert!(matches!(rx.next().await, Ok(Some(StreamEvent::Done(_)))));
        }
    }
}

#[test]
fn silent_protocol_events_refresh_the_progress_deadline() {
    runtime().block_on(async {
        tokio::time::pause();
        let frames = [
            "data: {\"type\":\"message_start\"}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        ];
        let chunks = stream::iter(frames).then(|frame| async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            Ok::<_, std::io::Error>(Bytes::from_static(frame.as_bytes()))
        });
        let resp = ::http::Response::new(reqwest::Body::wrap_stream(chunks));
        let mut rx = Incoming::new(
            resp.into(),
            WireFormat::Anthropic,
            ProviderId("anthropic".into()),
            "model",
            Secrets::default(),
            timeouts().sse_idle,
        );
        assert!(matches!(rx.next().await, Ok(Some(StreamEvent::Done(_)))));
    });
}

#[test]
fn terminal_event_drains_a_trailer_without_waiting_indefinitely() {
    runtime().block_on(async {
        tokio::time::pause();
        let trailer = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = trailer.clone();
        let chunks = stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: {\"type\":\"response.completed\",\"response\":{}}\n\n",
        ))])
        .chain(stream::once(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            seen.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(Bytes::from_static(b": trailing comment\n\n"))
        }))
        .chain(stream::pending());
        let resp = ::http::Response::new(reqwest::Body::wrap_stream(chunks));
        let mut rx = Incoming::new(
            resp.into(),
            WireFormat::Responses,
            ProviderId("openai".into()),
            "model",
            Secrets::default(),
            timeouts().sse_idle,
        );
        let out = tokio::time::timeout(Duration::from_millis(200), rx.next())
            .await
            .unwrap();
        assert!(matches!(out, Ok(Some(StreamEvent::Done(_)))));
        assert!(trailer.load(std::sync::atomic::Ordering::Relaxed));
        assert!(matches!(rx.next().await, Ok(None)));
    });
}
