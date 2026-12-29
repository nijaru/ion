use super::*;

fn refusal(status: u16, body: &str) -> Response {
    http::Response::builder()
        .status(status)
        .header("retry-after", "120")
        .header("x-request-id", "req-123")
        .body(body.to_owned())
        .unwrap()
        .into()
}

#[tokio::test(start_paused = true)]
async fn keyless_refusals_advance_and_expire_even_without_json() {
    for code in [402, 401, 403, 429] {
        for body in [
            "quota refusal: private message",
            r#"{"error":"private message"}"#,
        ] {
            let s = bind(&["firecrawl", "exa/lite"], true);
            let input = json!({"query":"q"});
            let exa = || response(200, json!({"results":[]}));
            let (calls, result) = script(&s, input.clone(), vec![refusal(code, body), exa()]).await;
            assert_eq!(calls.len(), 2);
            assert!(calls[0].headers().get("x-api-key").is_none());
            assert_eq!(calls[1].url().host_str(), Some("api.exa.ai"));
            let view = result.unwrap().model_view;
            assert!(
                view.contains("retry in 120s") && !view.contains("private"),
                "{view}"
            );
            advance(Duration::from_secs(119)).await;
            let (calls, result) = script(&s, input.clone(), vec![exa()]).await;
            assert!(result.is_ok() && calls.len() == 1);
            assert_eq!(calls[0].url().host_str(), Some("api.exa.ai"));
            advance(Duration::from_secs(1)).await;
            let (calls, result) = script(&s, input, vec![fire()]).await;
            assert!(result.is_ok());
            assert_eq!(calls[0].url().host_str(), Some("api.firecrawl.dev"));
        }
    }
}

#[tokio::test]
async fn keyless_outages_advance_but_reported_usage_always_stops() {
    for body in [
        "<html>private</html>",
        "bad gateway",
        "{}",
        r#"{"usage":{}}"#,
    ] {
        let (calls, out) = script(
            &bind(&["firecrawl", "exa/lite"], true),
            json!({"query":"q"}),
            vec![refusal(503, body), response(200, json!({"results":[]}))],
        )
        .await;
        if body.contains("usage") {
            assert!(out.is_err() && calls.len() == 1);
        } else {
            assert_eq!(calls.len(), 2);
            let view = out.unwrap().model_view;
            assert!(view.contains("keyless service outage") && !view.contains("private"));
        }
    }
}

#[tokio::test]
async fn exa_preserves_reported_cost_on_refusal_malformed_and_unusable_evidence() {
    for status in [402, 429, 200] {
        for results in [Value::Null, json!([{"url":"http://localhost/"}])] {
            let body =
                json!({"costDollars":{"total":0.004},"results":results,"error":"private message"});
            let (calls, out) = script(
                &bind(&["exa/lite", "firecrawl"], true),
                json!({"query":"q"}),
                vec![refusal(status, &body.to_string())],
            )
            .await;
            assert_eq!(calls.len(), 1);
            let err = out.unwrap_err();
            let message = err.to_string();
            for expected in [
                format!("HTTP {status}"),
                "req-123".into(),
                "Usage: $0.004".into(),
                "retry in 120s".into(),
                "no safe fallback".into(),
            ] {
                assert!(message.contains(&expected), "{message}");
            }
            assert!(!message.contains("private"));
            let ToolError::Observed { evidence, .. } = err else {
                panic!("missing failure evidence")
            };
            assert!(evidence.preview().unwrap().contains("$0.004"));
        }
    }
}

#[tokio::test]
async fn unreadable_metered_refusal_and_reflected_ids_fail_closed() {
    for body in [r#"{"costDollars":"#, "private", "[]", "", "  "] {
        let (calls, out) = script(
            &bind(&["exa/lite", "firecrawl"], true),
            json!({"query":"q"}),
            vec![refusal(402, body)],
        )
        .await;
        let message = out.unwrap_err().to_string();
        assert_eq!(calls.len(), 1);
        for expected in ["HTTP 402", "malformed", "uncertain billing", "req-123"] {
            assert!(message.contains(expected), "{message}");
        }
        assert!(!message.contains("private"));
    }
    let reply = http::Response::builder()
        .status(429)
        .header("x-credits-used", "0")
        .body("{}")
        .unwrap()
        .into();
    let (calls, out) = script(
        &bind(&["parallel/fast", "firecrawl"], true),
        json!({"query":"test"}),
        vec![reply],
    )
    .await;
    assert!(calls.len() == 1 && out.is_err());
    for id in ["mock-secret", "unsafe id", &"x".repeat(129)] {
        let reply = http::Response::builder()
            .status(402)
            .header("request-id", id)
            .body(json!({"requestId":id,"costDollars":{"total":0}}).to_string())
            .unwrap()
            .into();
        let (_, out) = script(
            &bind(&["exa/lite", "firecrawl"], true),
            json!({"query":"q"}),
            vec![reply],
        )
        .await;
        let message = out.unwrap_err().to_string();
        assert!(message.contains("$0") && !message.contains(id), "{message}");
    }
}

#[tokio::test(start_paused = true)]
async fn failed_chain_keeps_refusals_billing_and_remaining_cooldown() {
    let s = bind(&["parallel/fast", "firecrawl", "exa/lite"], true);
    let input = json!({"query":"q"});
    let (_, out) = script(&s, input.clone(), vec![
        response(402, json!({"error":"private"})), refusal(403, "private"),
        response(200, json!({"requestId":"billed", "usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12,"costUsd":0.1}})),
    ]).await;
    let message = out.unwrap_err().to_string();
    for expected in [
        "malformed evidence",
        "billed",
        "input_tokens=10",
        "output_tokens=2",
        "total_tokens=12",
        "costUsd=0.1",
        "earlier attempts: parallel/fast: insufficient credits",
        "firecrawl: keyless access refused",
    ] {
        assert!(message.contains(expected), "{message}");
    }
    assert!(!message.contains("private"));
    advance(Duration::from_millis(50100)).await;
    let (_, out) = script(
        &s,
        input,
        vec![response(403, json!({})), response(503, json!({}))],
    )
    .await;
    let message = out.unwrap_err().to_string();
    for expected in [
        "authentication rejected",
        "quota cooldown; retry in 70s",
        "uncertain billing",
    ] {
        assert!(message.contains(expected), "{message}");
    }
    let s = bind(&["firecrawl"], true);
    let (_, out) = script(&s, json!({"query":"q"}), vec![refusal(402, "limit")]).await;
    assert!(!out.unwrap_err().to_string().contains("No eligible"));
    let (_, out) = script(&s, json!({"query":"q"}), vec![]).await;
    let message = out.unwrap_err().to_string();
    assert!(message.contains("No eligible") && message.contains("retry in 120s"));
}
