use super::super::{
    gemini::{GEMINI_REPLAY, project_parts},
    gemini_request::stream_url,
};
use super::*;

fn request_for_gemini(id: &str) -> ModelRequest {
    let mut request = request();
    request.route = ModelRoute::direct(
        ModelRef {
            provider: "google".into(),
            model: id.into(),
        },
        ModelRouteReason::UserRequest,
    );
    request
}

async fn gemini_wire_failure(
    status: u16,
    mime: &str,
    body: &str,
    retry_after: Option<&str>,
) -> ProviderError {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let delay = retry_after.map_or(String::new(), |value| format!("Retry-After: {value}\r\n"));
    let response = format!(
        "HTTP/1.1 {status} Fixture\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n{delay}Connection: close\r\n\r\n{body}",
        body.len()
    );
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request_body(&mut socket).await;
        socket.write_all(response.as_bytes()).await.unwrap();
    });
    let service = HttpModelService::new(
        &endpoint,
        HttpWire::GeminiGenerateContent,
        Arc::new(|| Some("private-fixture-key".into())),
    )
    .unwrap();
    let failure = match service.stream(&request_for_gemini("gemini-4-neon")).await {
        Err(failure) => failure,
        Ok(mut stream) => stream.next().await.unwrap().unwrap_err(),
    };
    server.await.unwrap();
    failure
}

#[tokio::test]
async fn gemini_http_rate_limits_honor_both_retry_hints() {
    for (status, bucket, header, body_delay, kind, expected) in [
        (
            429,
            "GenerateRequestsPerMinutePerProjectPerModel",
            Some("2"),
            "0.25s",
            ProviderErrorKind::RateLimited,
            2000,
        ),
        (
            429,
            "GenerateRequestsPerMinutePerProjectPerModel",
            Some("1"),
            "2.000000001s",
            ProviderErrorKind::RateLimited,
            2001,
        ),
        (
            429,
            "GenerateRequestsPerMinutePerProjectPerModel",
            None,
            "0.075s",
            ProviderErrorKind::RateLimited,
            75,
        ),
        (
            503,
            "",
            None,
            "184467440737095516160s",
            ProviderErrorKind::Overloaded,
            u64::MAX,
        ),
    ] {
        let body = json!({"error":{
            "code":status,
            "status":if status == 429 { "RESOURCE_EXHAUSTED" } else { "UNAVAILABLE" },
            "message":"Try again later.",
            "details":[
                {"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":bucket}]},
                {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"-9s"},
                {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"2.1234567890s"},
                {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":body_delay}
            ]
        }});
        let failure =
            gemini_wire_failure(status, "application/json", &body.to_string(), header).await;
        assert_eq!(failure.kind, kind, "{failure:?}");
        assert_eq!(failure.retry_after_ms, Some(expected));
        assert!(failure.message.contains("Try again later."), "{failure:?}");
    }
}

#[tokio::test]
async fn gemini_http_daily_disabled_and_billing_quotas_override_retry_hints() {
    for detail in [
        json!({"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{
            "quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"
        }]}),
        json!({"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{
            "description":"Quota exceeded for Generate Content API requests per day"
        }]}),
        json!({"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{
            "quotaId":"GenerateRequestsPerMinutePerProjectPerModel-FreeTier","quotaValue":"0"
        }]}),
        json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXCEEDED","metadata":{
            "quota_limit":"GenerateRequestsPerDayPerProjectPerModel"
        }}),
        json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"BILLING_DISABLED"}),
    ] {
        let body = json!({"error":{
            "code":429, "status":"RESOURCE_EXHAUSTED",
            "message":"Limit reached. https://private.example/?key=URL_SECRET",
            "details":[detail, {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"0s"}]
        }});
        let failure =
            gemini_wire_failure(429, "application/json", &body.to_string(), Some("0")).await;
        assert_eq!(failure.kind, ProviderErrorKind::Quota, "{failure:?}");
        assert_eq!(failure.retry_after_ms, None);
        assert!(failure.message.contains("quota or billing limit reached"));
        assert!(
            failure
                .message
                .contains("RESOURCE_EXHAUSTED: Limit reached.")
        );
        assert!(!failure.message.contains("URL_SECRET"));
        assert!(!failure.message.contains("private.example"));
    }
}

#[tokio::test]
async fn gemini_sse_errors_classify_and_sanitize_bounded_diagnostics() {
    for (payload, header, kind, delay, text) in [
        (
            json!({"error":{
                "status":"RESOURCE_EXHAUSTED",
                "message":format!("Busy\nnow\u{1b}\u{202e} {}", "é".repeat(1000)),
                "details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"0.01s"}]
            }}),
            Some("1"),
            ProviderErrorKind::RateLimited,
            Some(1000),
            "Busy now",
        ),
        (
            json!({"error":{
                "code":429,"status":"RESOURCE_EXHAUSTED","message":"Daily limit reached.",
                "details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{
                    "quotaMetric":"generativelanguage.googleapis.com/generate_requests_per_day",
                    "quotaDimensions":{"project":"HIDDEN_METADATA"}
                }]}]
            }}),
            None,
            ProviderErrorKind::Quota,
            None,
            "Daily limit reached.",
        ),
        (
            json!({"error":{
                "code":400,"status":"INVALID_ARGUMENT",
                "message":"Check the request. private-fixture-key is an echoed credential."
            }}),
            None,
            ProviderErrorKind::InvalidRequest,
            None,
            "Check the request. [redacted]",
        ),
        (
            json!({"error":{"code":403,"status":"PERMISSION_DENIED","message":"Denied. Authorization: Bearer HIDDEN_HEADER"}}),
            Some("1"),
            ProviderErrorKind::Permission,
            None,
            "Denied. [redacted]",
        ),
    ] {
        let body = format!("event: error\ndata: {payload}\n\n");
        let failure = gemini_wire_failure(200, "text/event-stream", &body, header).await;
        assert_eq!(failure.kind, kind, "{failure:?}");
        assert_eq!(failure.retry_after_ms, delay);
        assert!(failure.message.contains(text), "{failure:?}");
        assert!(failure.message.chars().count() <= 600);
        assert!(!failure.message.chars().any(char::is_control));
        assert!(!failure.message.contains(['\u{202e}', '\u{1b}']));
        assert!(!failure.message.contains("HIDDEN"));
        assert!(!failure.message.contains("private-fixture-key"));
    }
}

#[tokio::test]
async fn gemini_http_status_owns_classification_with_conflicting_error_body() {
    let body = json!({"error":{
        "code":429,"status":"RESOURCE_EXHAUSTED","message":"Authentication failed.",
        "details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"0s"}]
    }});
    let failure = gemini_wire_failure(401, "application/json", &body.to_string(), Some("0")).await;
    assert_eq!(failure.kind, ProviderErrorKind::Authentication);
    assert_eq!(failure.retry_after_ms, None);
    assert!(failure.message.contains("HTTP 401"));
}

#[test]
fn gemini_prompt_feedback_reports_block_reason_without_candidate() {
    let request = request_for_gemini("gemini-4-neon");
    let output = OutputContract::from(&request);
    for (feedback, detail) in [
        (
            json!({"blockReason":"BLOCKLIST"}),
            "Gemini blocked the prompt: BLOCKLIST",
        ),
        (
            json!({"blockReason":"SAFETY","blockReasonMessage":"Revise\nthe prompt. x-goog-api-key: HIDDEN"}),
            "Gemini blocked the prompt: SAFETY: Revise the prompt. [redacted]",
        ),
    ] {
        let failure = GeminiState::default()
            .accept(&json!({"promptFeedback":feedback}), &output)
            .unwrap_err();
        assert_eq!(failure.kind, ProviderErrorKind::Safety);
        assert_eq!(failure.message, detail);
        assert_eq!(failure.retry_after_ms, None);
    }
}

#[test]
fn gemini_failed_finish_takes_precedence_over_unusable_terminal_parts() {
    let request = request_for_gemini("gemini-4-neon");
    let output = OutputContract::from(&request);
    for (reason, kind) in [
        ("SAFETY", ProviderErrorKind::Safety),
        ("RECITATION", ProviderErrorKind::Safety),
        ("PROHIBITED_CONTENT", ProviderErrorKind::Safety),
        ("BLOCKLIST", ProviderErrorKind::Safety),
        ("SPII", ProviderErrorKind::Safety),
        ("MALFORMED_FUNCTION_CALL", ProviderErrorKind::InvalidRequest),
        ("UNEXPECTED_TOOL_CALL", ProviderErrorKind::InvalidRequest),
        ("OTHER", ProviderErrorKind::InvalidRequest),
        ("CONTINUATION", ProviderErrorKind::Unsupported),
        ("MAX_TOKENS", ProviderErrorKind::InvalidRequest),
    ] {
        let mut state = GeminiState::default();
        let provisional = json!({"candidates":[{"content":{"parts":[
            {"functionCall":{"name":"read"},"thoughtSignature":"YQ=="}
        ]}}]});
        assert_eq!(
            state.accept(&provisional, &output).unwrap(),
            vec![ModelStreamEvent::OutputObserved]
        );
        let terminal = json!({
            "usageMetadata":{"candidatesTokenCount":7},
            "candidates":[{
                "finishReason":reason, "finishMessage":format!("Stopped\nby provider. {}", "é".repeat(1000)),
                "content":{"parts":[{"functionCall":{"name":"read","args":"partial JSON"}}]}
            }]
        });
        assert!(matches!(
            state.accept(&terminal, &output).unwrap().as_slice(),
            [ModelStreamEvent::Usage(Usage {
                output_tokens: Some(7),
                ..
            })]
        ));
        let failure = state.pending_error.take().unwrap();
        assert_eq!(failure.kind, kind, "{failure:?}");
        assert!(
            failure
                .message
                .contains(&format!("{reason}: Stopped by provider.")),
            "{failure:?}"
        );
        assert!(failure.message.chars().count() <= 600);
        assert!(!failure.message.chars().any(char::is_control));
        assert_eq!(failure.retry_after_ms, None);
    }
}

#[test]
fn gemini_effort_preflight_and_encoding_share_exact_profiles() {
    let service = HttpModelService::new(
        "http://127.0.0.1:1",
        HttpWire::GeminiGenerateContent,
        Arc::new(|| None),
    )
    .unwrap();
    for (id, levels) in [
        ("gemini-4-neon", 4),
        ("gemini-4-hydrogen", 4),
        ("gemini-4-carbon", 3),
        ("gemini-4-argon", 3),
        ("gemini-3.8-flash", 3),
        ("gemini-3.7-flash", 3),
        ("gemini-3.6-flash", 3),
        ("gemini-3.5-flash", 3),
        ("gemini-3.5-flash-lite", 3),
        ("gemini-4-neon-custom", 0),
    ] {
        let mut r = request_for_gemini(id);
        service
            .validate_controls(&r.route.effective, &r.controls)
            .unwrap();
        assert_eq!(
            gemini_body(&r).unwrap()["generationConfig"],
            json!({"maxOutputTokens":1024,"candidateCount":1}),
            "{id}"
        );
        for (reasoning, level) in [
            (Reasoning::Low, "LOW"),
            (Reasoning::Medium, "MEDIUM"),
            (Reasoning::High, "HIGH"),
            (Reasoning::XHigh, "XHIGH"),
        ]
        .into_iter()
        .take(levels)
        {
            r.controls.reasoning = reasoning;
            service
                .validate_controls(&r.route.effective, &r.controls)
                .unwrap();
            assert_eq!(
                gemini_body(&r).unwrap()["generationConfig"]["thinkingConfig"],
                json!({"thinkingLevel":level,"includeThoughts":true}),
                "{id} {reasoning}"
            );
        }
    }
}

#[tokio::test]
async fn gemini_unsupported_controls_refuse_before_transport() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = HttpModelService::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        HttpWire::GeminiGenerateContent,
        Arc::new(|| -> Option<String> {
            panic!("unsupported controls must fail before credential lookup")
        }),
    )
    .unwrap();
    for (id, reasoning, temperature, top_p) in [
        ("gemini-4-argon", Reasoning::XHigh, None, None),
        ("gemini-4-carbon", Reasoning::XHigh, None, None),
        ("gemini-3.8-flash", Reasoning::XHigh, None, None),
        ("gemini-3.7-flash", Reasoning::XHigh, None, None),
        ("gemini-3.6-flash", Reasoning::XHigh, None, None),
        ("gemini-3.5-flash", Reasoning::XHigh, None, None),
        ("gemini-3.5-flash-lite", Reasoning::XHigh, None, None),
        ("gemini-4-neon-custom", Reasoning::Low, None, None),
        ("gemini-4-neon-custom", Reasoning::XHigh, None, None),
        ("gemini-4-neon", Reasoning::Off, None, None),
        ("gemini-4-neon", Reasoning::Max, None, None),
        ("gemini-4-neon", Reasoning::BudgetTokens(1024), None, None),
        ("gemini-4-neon", Reasoning::ProviderDefault, Some(0.5), None),
        ("gemini-4-neon", Reasoning::ProviderDefault, None, Some(0.5)),
    ] {
        let mut r = request_for_gemini(id);
        r.controls.reasoning = reasoning;
        r.controls.temperature = temperature;
        r.controls.top_p = top_p;
        let preflight = service
            .validate_controls(&r.route.effective, &r.controls)
            .unwrap_err();
        assert_eq!(preflight.kind, ProviderErrorKind::Unsupported, "{id}");
        let failure = service
            .stream(&r)
            .await
            .err()
            .expect("request was accepted");
        assert_eq!(failure.kind, preflight.kind, "{id}");
        assert_eq!(failure.message, preflight.message, "{id}");
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}

#[test]
fn gemini_tool_schema_normalizes_only_supported_constants_at_schema_positions() {
    let mut r = request_for_gemini("gemini-4-neon");
    let original = json!({
        "type":"object",
        "$defs":{"mode":{"const":"test"}},
        "definitions":{"level":{"const":1.5}},
        "properties":{
            "const":{"const":"named property"},
            "mode":{"$ref":"#/$defs/mode"},
            "list":{"items":{"properties":{"number":{"const":-2}}}},
            "tuple":{"items":[{"const":"first"}, {"const":2}]},
            "alternatives":{"anyOf":[{"const":"a"},{"oneOf":[{"const":1},{"allOf":[{"const":2}]}]}]},
            "existing":{"enum":["a","b"],"const":"a"},
            "flag":{"type":"boolean","const":true},
            "null":{"const":null},
            "object":{"const":{"const":"literal"}},
            "array":{"const":[1,2]},
            "literal":{"default":{"const":1},"examples":[{"const":2}],"x-data":{"const":3}}
        }
    });
    r.tools[0].input_schema = original.clone();
    let body = gemini_body(&r).unwrap();
    assert_eq!(
        body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"],
        json!({
            "type":"object",
            "$defs":{"mode":{"enum":["test"]}},
            "definitions":{"level":{"enum":[1.5]}},
            "properties":{
                "const":{"enum":["named property"]},
                "mode":{"$ref":"#/$defs/mode"},
                "list":{"items":{"properties":{"number":{"enum":[-2]}}}},
                "tuple":{"items":[{"enum":["first"]},{"enum":[2]}]},
                "alternatives":{"anyOf":[{"enum":["a"]},{"oneOf":[{"enum":[1]},{"allOf":[{"enum":[2]}]}]}]},
                "existing":{"enum":["a","b"],"const":"a"},
                "flag":{"type":"boolean","const":true},
                "null":{"const":null},
                "object":{"const":{"const":"literal"}},
                "array":{"const":[1,2]},
                "literal":{"default":{"const":1},"examples":[{"const":2}],"x-data":{"const":3}}
            }
        })
    );
    assert_eq!(r.tools[0].input_schema, original);
}

#[test]
fn gemini_tool_schema_bounds_depth_before_copying_schemas_or_literals() {
    let mut r = request_for_gemini("gemini-4-neon");
    for keyword in ["items", "default"] {
        let mut nested = json!({"const":1});
        for _ in 0..61 {
            nested = json!({keyword:nested});
        }
        r.tools[0].input_schema = json!({"type":"object","properties":{"deep":nested}});
        assert!(gemini_body(&r).is_ok(), "{keyword}");
        let nested = r.tools[0].input_schema["properties"]["deep"].take();
        r.tools[0].input_schema["properties"]["deep"] = json!({keyword:nested});
        let error = gemini_body(&r).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest, "{keyword}");
        assert_eq!(error.message, "Gemini tool schema exceeds JSON depth 64");
    }
}

#[test]
fn gemini_calling_modes_preserve_tool_choice_for_verified_and_custom_models() {
    for model in [
        "gemini-4-neon",
        "gemini-3.8-flash",
        "gemini-2.5-flash",
        "custom",
    ] {
        let mut r = request_for_gemini(model);
        for schema in [
            json!({"type":"object","properties":{"path":{"type":"string"}}}),
            json!({"type":"object","properties":{"path":{"type":"string"}},
                "required":["path"],"additionalProperties":false}),
            json!({"type":"object","$defs":{"path":{"type":"string"}},
                "properties":{"path":{"$ref":"#/$defs/path"}}}),
        ] {
            r.tools[0].input_schema = schema;
            for (choice, config) in [
                (ToolChoice::Auto, json!({"mode":"AUTO"})),
                (ToolChoice::Required, json!({"mode":"ANY"})),
                (
                    ToolChoice::Named("read".into()),
                    json!({"mode":"ANY","allowedFunctionNames":["read"]}),
                ),
            ] {
                r.controls.tool_choice = choice;
                assert_eq!(
                    gemini_body(&r).unwrap()["toolConfig"],
                    json!({"functionCallingConfig":config}),
                    "{model}"
                );
            }
        }
        r.controls.tool_choice = ToolChoice::None;
        let body = gemini_body(&r).unwrap();
        assert!(body.get("tools").is_none() && body.get("toolConfig").is_none());
        r.tools.clear();
        r.controls.tool_choice = ToolChoice::Auto;
        let body = gemini_body(&r).unwrap();
        assert!(body.get("tools").is_none() && body.get("toolConfig").is_none());
    }
}

#[test]
fn gemini_api_base_cannot_override_the_selected_model_or_carry_a_query() {
    let wire = HttpWire::GeminiGenerateContent;
    let base = HttpModelService::resolve_endpoint("https://example.invalid/proxy/", wire).unwrap();
    assert_eq!(base, "https://example.invalid/proxy/v1beta");
    let base = Url::parse(&base).unwrap();
    assert_eq!(
        stream_url(&base, "gemini-4-hydrogen").unwrap().as_str(),
        "https://example.invalid/proxy/v1beta/models/gemini-4-hydrogen:streamGenerateContent?alt=sse"
    );
    for id in [
        "../models/other",
        "",
        "..",
        "a:generateContent",
        "foo?key=private",
        "a%2fb",
    ] {
        assert!(stream_url(&base, id).is_err(), "{id}");
    }
    for address in [
        "https://example.invalid/v1beta?key=bad",
        "https://example.invalid/v1beta/models/other:streamGenerateContent",
    ] {
        assert!(HttpModelService::resolve_endpoint(address, wire).is_err());
    }
}

#[test]
fn gemini_native_replay_keeps_signed_part_boundaries_and_checks_projection() {
    let mut r = request_for_gemini("gemini-4-hydrogen");
    let parts = vec![
        json!({"text":"Hel","thoughtSignature":"YQ=="}),
        json!({"text":"lo"}),
        json!({"text":"thought summary","thought":true,"thoughtSignature":"Yg=="}),
        json!({"functionCall":{"name":"read","id":"wire","args":{"path":"a"}},"thoughtSignature":"Yw=="}),
    ];
    let content: Vec<_> = project_parts(&parts)
        .unwrap()
        .into_iter()
        .filter(|part| !matches!(part, Content::Thinking(_)))
        .collect();
    assert_eq!(content[0], Content::Text("Hello".into()));
    assert!(matches!(&content[1], Content::ToolCall(call) if call.id == "gemini-3"));
    r.messages.push(Message {
        role: Role::Assistant,
        content,
        provider_replay: Some(ProviderReplay::new(
            "google",
            GEMINI_REPLAY,
            json!({"model":"gemini-4-hydrogen","parts":parts}),
        )),
    });
    let image = ion_ai::ImageContent::from_bytes(&[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240,
        31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ])
    .unwrap();
    r.messages[0].content.push(Content::Image(image.clone()));
    r.messages.push(Message {
        role: Role::Tool,
        provider_replay: None,
        content: vec![Content::ToolResult(ToolResult {
            call_id: "gemini-3".into(),
            name: "read".into(),
            result: json!("refused"),
            is_error: true,
            images: vec![image.clone()],
        })],
    });
    let body = gemini_body(&r).unwrap();
    assert_eq!(
        body["contents"][0]["parts"][1],
        json!({"inlineData":{
            "mimeType":"image/png","data":image.data()
        }})
    );
    assert_eq!(body["contents"][1]["parts"], json!(parts));
    assert_eq!(
        body["contents"][2],
        json!({"role":"user","parts":[{"functionResponse":{
            "name":"read", "id":"wire", "response":{"error":"refused","images":[{"$ref":"ion-image-0"}]},
            "parts":[{"inlineData":{"mimeType":"image/png","data":image.data(),"displayName":"ion-image-0"}}]
        }}]})
    );
    r.route.effective.model = "other".into();
    assert_eq!(
        gemini_body(&r).unwrap_err().kind,
        ProviderErrorKind::Unsupported
    );
    r.route.effective.model = "gemini-4-hydrogen".into();
    r.messages[1].content[0] = Content::Text("tampered".into());
    assert_eq!(
        gemini_body(&r).unwrap_err().kind,
        ProviderErrorKind::InvalidRequest
    );
    r.messages[1].provider_replay = None;
    assert_eq!(
        gemini_body(&r).unwrap_err().kind,
        ProviderErrorKind::Unsupported
    );
}

#[test]
fn gemini_tool_images_follow_model_family_without_splitting_parallel_responses() {
    let red = ion_ai::normalize_rgba(1, 1, vec![255, 0, 0, 255])
        .unwrap()
        .content;
    let blue = ion_ai::normalize_rgba(1, 1, vec![0, 0, 255, 255])
        .unwrap()
        .content;
    let native = [
        json!({"functionCall":{"name":"read","id":"first","args":{}},"thoughtSignature":"YQ=="}),
        json!({"functionCall":{"name":"read","args":{}}}),
    ];
    for (model, separate_images) in [
        ("gemini-4-neon", false),
        ("gemini-4-hydrogen", false),
        ("gemini-4-carbon", false),
        ("gemini-4-argon", false),
        ("gemini-3.8-flash", false),
        ("gemini-3.7-flash", false),
        ("gemini-3.6-flash", false),
        ("gemini-3.5-flash", false),
        ("gemini-3.5-flash-lite", false),
        ("vendor-gemini-4-argon", false),
        ("unversioned-custom", false),
        ("gemini-2.5-flash", true),
        ("vendor-GEMINI-2.5-pro", true),
        ("gemini-live-2.5-flash", true),
    ] {
        let mut r = request_for_gemini(model);
        r.messages.push(Message {
            role: Role::Assistant,
            content: project_parts(&native).unwrap(),
            provider_replay: Some(ProviderReplay::new(
                "google",
                GEMINI_REPLAY,
                json!({"model":model,"parts":native}),
            )),
        });
        // Results can arrive in reverse order. Wire parts follow the signed calls.
        for (id, result, is_error, images) in [
            (
                "gemini-1",
                json!({"message":"partial"}),
                true,
                vec![blue.clone(), red.clone()],
            ),
            (
                "gemini-0",
                json!({"path":"red.png"}),
                false,
                vec![red.clone()],
            ),
        ] {
            r.messages.push(Message {
                role: Role::Tool,
                provider_replay: None,
                content: vec![Content::ToolResult(ToolResult {
                    call_id: id.into(),
                    name: "read".into(),
                    result,
                    is_error,
                    images,
                })],
            });
        }
        r.messages.push(Message {
            role: Role::User,
            provider_replay: None,
            content: vec![Content::Text("next".into())],
        });
        let body = gemini_body(&r).unwrap();
        assert_eq!(
            body["contents"][1],
            json!({"role":"model","parts":native}),
            "{model}"
        );
        let mut expected = if separate_images {
            vec![
                json!({"role":"user","parts":[
                    {"functionResponse":{"name":"read","id":"first","response":{"output":{"path":"red.png"}}}},
                    {"functionResponse":{"name":"read","response":{"error":{"message":"partial"}}}}
                ]}),
                json!({"role":"user","parts":[{"text":"Tool result image:"},
                    {"inlineData":{"mimeType":"image/png","data":red.data()}}
                ]}),
                json!({"role":"user","parts":[{"text":"Tool result image:"},
                    {"inlineData":{"mimeType":"image/png","data":blue.data()}},
                    {"inlineData":{"mimeType":"image/png","data":red.data()}}
                ]}),
            ]
        } else {
            vec![json!({"role":"user","parts":[
                {"functionResponse":{"name":"read","id":"first",
                    "response":{"output":{"path":"red.png"},"images":[{"$ref":"ion-image-0"}]},
                    "parts":[{"inlineData":{"mimeType":"image/png","data":red.data(),"displayName":"ion-image-0"}}]
                }},
                {"functionResponse":{"name":"read",
                    "response":{"error":{"message":"partial"},"images":[{"$ref":"ion-image-0"},{"$ref":"ion-image-1"}]},
                    "parts":[
                        {"inlineData":{"mimeType":"image/png","data":blue.data(),"displayName":"ion-image-0"}},
                        {"inlineData":{"mimeType":"image/png","data":red.data(),"displayName":"ion-image-1"}}
                    ]
                }}
            ]})]
        };
        expected.push(json!({"role":"user","parts":[{"text":"next"}]}));
        assert_eq!(
            body["contents"].as_array().unwrap()[2..],
            expected,
            "{model}"
        );
    }
}

#[test]
fn gemini_finish_and_accounting_do_not_promote_partial_calls() {
    let r = request_for_gemini("gemini-4-hydrogen");
    let output = OutputContract::from(&r);
    let mut state = GeminiState::default();
    let offered = json!({"candidates":[{"content":{"parts":[{
        "functionCall":{"name":"read","args":{}},"thoughtSignature":"YQ=="
    }]}}]});
    assert_eq!(
        state.accept(&offered, &output).unwrap(),
        vec![ModelStreamEvent::OutputObserved]
    );
    let events = state
        .accept(
            &json!({"candidates":[{"finishReason":"MAX_TOKENS"}]}),
            &output,
        )
        .unwrap();
    assert!(events.is_empty());
    assert!(
        state
            .pending_error
            .take()
            .unwrap()
            .message
            .contains("MAX_TOKENS")
    );
    for bad in [
        json!({"candidates":[{},{}]}),
        json!({"candidates":[{"index":1,"finishReason":"STOP"}]}),
        json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","willContinue":true}}]}}]}),
    ] {
        assert!(GeminiState::default().accept(&bad, &output).is_err());
    }
    let mut state = GeminiState::default();
    state.accept(&json!({"usageMetadata":{"promptTokenCount":20,"cachedContentTokenCount":10,"thoughtsTokenCount":3}}), &output).unwrap();
    let events = state
        .accept(
            &json!({"usageMetadata":{"candidatesTokenCount":4},"candidates":[{
                "content":{"parts":[{"text":"partial"}]},"finishReason":"MAX_TOKENS"
            }]}),
            &output,
        )
        .unwrap();
    let ModelStreamEvent::Completed(response) = events.last().unwrap() else {
        panic!("missing terminal event")
    };
    assert_eq!(
        response.termination,
        ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens)
    );
    assert_eq!(response.usage.input_tokens, Some(20));
    assert_eq!(response.usage.cache_read_input_tokens, Some(10));
    assert_eq!(response.usage.output_tokens, Some(7));
}
