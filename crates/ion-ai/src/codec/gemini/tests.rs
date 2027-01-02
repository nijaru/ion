use super::*;

#[test]
fn malformed_containers_fail_before_any_candidate_is_applied() {
    for val in [
        json!({"candidates":{}}),
        json!({"candidates":[{"content":false}]}),
        json!({"candidates":[{"content":{"parts":{}}}]}),
        json!({"candidates":[{"content":{"parts":[{"text":"prefix"}, false]}}]}),
        json!({"candidates":[{"content":{"parts":[{"text":"prefix"}, {"functionCall":42}]}}]}),
        frame(json!([{"text":"prefix"}, {"text":"x","functionCall":{"name":"read","args":{}}}])),
        frame(
            json!([{"text":"prefix"}, {"text":"x","inlineData":{"mimeType":"image/png","data":"AA=="}}]),
        ),
        frame(json!([{"text":"prefix"}, {"fileData":{},"executableCode":{}}])),
    ] {
        let mut dec = GeminiDecoder::default();
        let err = dec.feed(&crate::codec::tests::event(val)).unwrap_err();
        assert!(matches!(err, WireError::Protocol(_)));
        assert!(dec.parts.is_empty());
        assert_eq!(dec.finish(), Err(err));
    }
}
use crate::codec::tests as fixture;
use crate::{Message, ToolSpec};

#[test]
fn signature_only_parts_are_not_data_conflicts() {
    let mut dec = GeminiDecoder::default();
    dec.feed(&fixture::event(frame(
        json!([{"thoughtSignature":"signed", "text":null}]),
    )))
    .unwrap();
    assert!(
        matches!(&dec.parts[0], ContentPart::Reasoning { sig: Some(sig), .. } if sig.payload["thoughtSignature"] == "signed")
    );
}

#[test]
fn only_changed_usage_is_progress() {
    let mut dec = GeminiDecoder::default();
    for (usage, changed) in [
        (json!({}), false),
        (json!({"promptTokenCount":3}), true),
        (json!({}), false),
        (json!({"promptTokenCount":3}), false),
        (json!({"thoughtsTokenCount":1}), true),
    ] {
        let ev = fixture::event(json!({"usageMetadata":usage}));
        assert_eq!(
            matches!(dec.frame(&ev).unwrap(), Frame::Progress(_)),
            changed
        );
    }
}

#[test]
fn retry_info_rounds_up_and_ignores_unrelated_details() {
    for (delay, expected) in [
        ("12s", Some(12_000)),
        ("1.001s", Some(1001)),
        ("0.000000001s", Some(1)),
        ("-1s", None),
        ("5ms", None),
    ] {
        let ev = fixture::event(json!({"error":{
            "status":"RESOURCE_EXHAUSTED","message":"busy",
            "details":[
                {"@type":"other","retryDelay":"99s"},
                {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":delay}
            ]
        }}));
        let err = GeminiDecoder::default().feed(&ev).unwrap_err();
        assert_eq!(err.retry_after_ms(), expected, "{delay}");
    }
}

#[test]
fn quota_failures_distinguish_allowances_from_burst_limits() {
    for (violation, retryable) in [
        (json!({"quotaId":"RequestsPerMinutePerUser"}), true),
        (
            json!({"quotaId":"RequestsPerMinutePerUser","quotaValue":"60"}),
            true,
        ),
        (
            json!({"quotaId":"RequestsPerMinutePerUser","quotaValue":"0"}),
            false,
        ),
        (json!({"quotaValue":0}), false),
        (
            json!({"quotaId":"TokensPerDayPerUser","quotaValue":"250"}),
            false,
        ),
        (json!({"quotaId":"RequestsPerMonthPerProject"}), false),
    ] {
        let ev = fixture::event(json!({"error":{
            "code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded",
            "details":[
                {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"2s"},
                {"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[
                    {"quotaId":"TokensPerMinutePerProject"}, violation
                ]}
            ]
        }}));
        let err = GeminiDecoder::default().feed(&ev).unwrap_err();
        assert_eq!(err.is_retryable(), retryable, "{violation}");
        assert_eq!(err.retry_after_ms(), retryable.then_some(2000));
    }
}

#[test]
fn numeric_stream_errors_are_retryable() {
    for code in [429, 503] {
        let ev = fixture::event(json!({"error":{"code":code,"message":"busy"}}));
        let err = GeminiDecoder::default().feed(&ev).unwrap_err();
        assert!(err.is_retryable());
        assert!(matches!(
            (code, err),
            (429, WireError::RateLimit { .. }) | (503, WireError::Transport(_))
        ));
    }
}

#[test]
fn off_requires_zero_budget_support() {
    let mut req = fixture::request("google");
    req.effort = Some(Effort::Off);
    req.model.model.0 = "gemini-2.5-flash".into();
    assert_eq!(
        encode_request(&req).unwrap()["generationConfig"]["thinkingConfig"],
        json!({"thinkingBudget":0})
    );
    for model in [
        "gemini-2.5-pro",
        "gemini-3-flash-preview",
        "models/gemini-4-neon",
        "gemini-3.8-flash",
    ] {
        req.model.model.0 = model.into();
        req.effort = None;
        assert!(
            encode_request(&req).unwrap()["generationConfig"]
                .get("thinkingConfig")
                .is_none()
        );
        req.effort = Some(Effort::Off);
        assert!(encode_request(&req).is_err());
    }
}

#[test]
fn effort_choices_match_native_levels_and_budgets() {
    let mut req = fixture::request("google");
    for (model, minimal, highest) in [
        ("gemini-4-argon", "LOW", "HIGH"),
        ("gemini-4-carbon", "LOW", "HIGH"),
        ("models/gemini-4-neon", "LOW", "XHIGH"),
        ("gemini-4-hydrogen", "LOW", "XHIGH"),
        ("models/gemini-3.8-flash", "LOW", "HIGH"),
        ("gemini-3.1-pro-preview", "LOW", "HIGH"),
        ("gemini-3-flash-preview", "MINIMAL", "HIGH"),
        ("models/gemini-flash-latest", "LOW", "HIGH"),
        ("gemini-pro-latest", "LOW", "HIGH"),
        ("gemini-flash-lite-latest", "MINIMAL", "HIGH"),
        ("gemini-robotics-er-2-preview", "MINIMAL", "HIGH"),
        ("gemini-helium", "MINIMAL", "XHIGH"),
    ] {
        req.model.model.0 = model.into();
        for (level, expected) in [(Effort::Minimal, minimal), (Effort::XHigh, highest)] {
            req.effort = Some(level);
            let out = encode_request(&req).unwrap();
            assert_eq!(
                out["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                expected
            );
        }
    }
    for (model, minimal, high) in [
        ("gemini-2.5-pro", 128, 32768),
        ("gemini-2.5-flash", 128, 24576),
        ("gemini-2.5-flash-lite", 512, 24576),
    ] {
        req.model.model.0 = model.into();
        assert_eq!(supported_efforts(model), &Effort::ALL[..4]);
        for (level, expected) in [
            (Effort::Minimal, minimal),
            (Effort::High, high),
            (Effort::XHigh, high),
        ] {
            req.effort = Some(level);
            let out = encode_request(&req).unwrap();
            assert_eq!(
                out["generationConfig"]["thinkingConfig"]["thinkingBudget"],
                expected
            );
        }
    }
}

fn frame(parts: Value) -> Value {
    json!({"candidates":[{"content":{"parts":parts}}]})
}

#[test]
fn continuation_is_an_output_limit() {
    let mut dec = GeminiDecoder::default();
    dec.feed(&fixture::event(json!({"candidates":[{
        "content":{"parts":[{"text":"partial"}]}, "finishReason":"CONTINUATION"
    }]})))
    .unwrap();
    assert_eq!(dec.finish().unwrap().stop, StopReason::MaxTokens);
}

#[test]
fn malformed_response_is_retryable_but_a_rejected_call_is_not() {
    for (reason, retry) in [
        ("MALFORMED_RESPONSE", true),
        ("MALFORMED_FUNCTION_CALL", false),
        ("UNEXPECTED_TOOL_CALL", false),
    ] {
        let mut dec = GeminiDecoder::default();
        let ev = fixture::event(json!({"candidates":[{"finishReason":reason}]}));
        let err = dec.feed(&ev).unwrap_err();
        assert_eq!(err.is_retryable(), retry);
        assert!(err.to_string().contains(reason));
        assert_eq!(dec.finish().unwrap_err(), err);
    }
}

#[test]
fn signs_the_original_parts_and_drops_foreign_signatures() {
    let mut req = fixture::request("gemini");
    let mut dec = GeminiDecoder::for_model(req.model.provider.clone(), &req.model.model.0);
    let vals = [
        json!({"thought":true,"text":"plan","thoughtSignature":"think"}),
        json!({"text":"hi","thoughtSignature":"text-sig"}),
        json!({"functionCall":{"name":"one","id":"a","args":{"x":1}},"thoughtSignature":"call-sig"}),
        json!({"functionCall":{"name":"two","id":"b","args":{}}}),
    ];
    for val in &vals {
        dec.feed(&fixture::event(frame(json!([val])))).unwrap();
    }
    let out = dec.feed(&fixture::event(json!({
        "responseId":"r","candidates":[{"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":23,"cachedContentTokenCount":17,"candidatesTokenCount":2,"thoughtsTokenCount":3}
    }))).unwrap();
    assert!(out.is_empty());
    let resp = dec.finish().unwrap();
    assert_eq!(resp.stop, StopReason::ToolUse);
    assert_eq!(
        resp.usage.unwrap(),
        Usage {
            input: 23,
            output: 5,
            cache_read: 17,
            cache_write: 0
        }
    );
    assert!(resp.parts.contains(&ContentPart::Text("hi".into())));
    req.effort = Some(Effort::XHigh);
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    req.messages.push(Message {
        role: Role::Tool,
        parts: vec![ContentPart::ToolResult {
            call_id: "a".into(),
            name: "one".into(),
            text: "result".into(),
            images: vec![],
            is_error: false,
        }],
    });
    req.messages.push(Message {
        role: Role::Tool,
        parts: vec![ContentPart::ToolResult {
            call_id: "b".into(),
            name: "two".into(),
            text: "failed".into(),
            images: vec![],
            is_error: true,
        }],
    });
    req.tools.push(ToolSpec {
        name: "one".into(),
        description: "One".into(),
        schema: json!({"type":"object"}),
    });
    let val = encode_request(&req).unwrap();
    assert_eq!(val["systemInstruction"]["parts"][0]["text"], "instructions");
    assert_eq!(val["contents"][1]["parts"], json!(vals));
    assert_eq!(
        val["contents"][2]["parts"][0]["functionResponse"]["id"],
        "a"
    );
    assert_eq!(
        val["contents"][2]["parts"][1]["functionResponse"]["response"],
        json!({"error":"failed"})
    );
    assert_eq!(
        val["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "HIGH"
    );
    assert_eq!(val["tools"][0]["functionDeclarations"][0]["name"], "one");
    req.validated_tools = true;
    req.inactive_tools = std::mem::take(&mut req.tools);
    let none = encode_request(&req).unwrap();
    assert_eq!(none["contents"], val["contents"]);
    assert_eq!(none["tools"], val["tools"]);
    assert_eq!(
        none["toolConfig"]["functionCallingConfig"],
        json!({"mode":"NONE"})
    );
    req.tools = req.inactive_tools.clone();
    assert!(encode_request(&req).is_err());
    req.inactive_tools.clear();
    req.validated_tools = false;
    req.model.model.0 = "other-model".into();
    let val = encode_request(&req).unwrap();
    assert_eq!(
        val["contents"][1]["parts"],
        json!([
            {"text":"hi"},
            {"functionCall":{"name":"one","id":"a","args":{"x":1}}},
            {"functionCall":{"name":"two","id":"b","args":{}}}
        ])
    );
    assert_eq!(
        val["contents"][2]["parts"][0]["functionResponse"]["id"],
        "a"
    );
}

#[test]
fn rejects_missing_signature_even_if_thinking_arrives_late() {
    let mut dec = GeminiDecoder::default();
    dec.feed(&fixture::event(frame(
        json!([{"functionCall":{"name":"one","id":"a","args":{}}}]),
    )))
    .unwrap();
    let out = dec.feed(&fixture::event(json!({
        "candidates":[{"finishReason":"STOP"}],"usageMetadata":{"thoughtsTokenCount":1}
    })));
    assert!(matches!(out, Err(WireError::Protocol(_))));

    let mut dec = GeminiDecoder::default();
    let out = dec.feed(&fixture::event(frame(json!([
        {"thought":true,"text":"plan"},{"functionCall":{"name":"one","args":{}}}
    ]))));
    assert!(matches!(out, Err(WireError::Protocol(_))));
}

#[test]
fn rejects_duplicate_and_malformed_calls() {
    for parts in [
        json!([{"functionCall":{"id":"a","name":"one","args":{}}},{"functionCall":{"id":"a","name":"two","args":{}}}]),
        json!([{"functionCall":{"name":"one","args":"{"}}]),
    ] {
        let mut dec = GeminiDecoder::default();
        let err = dec.feed(&fixture::event(frame(parts))).unwrap_err();
        assert!(matches!(err, WireError::Protocol(_)));
        assert_eq!(dec.finish(), Err(err));
    }
}

#[test]
fn token_limit_discards_signed_and_partial_calls_but_eof_is_truncated() {
    for reason in [None, Some("STOP"), Some("MAX_TOKENS"), Some("CONTINUATION")] {
        let mut dec = GeminiDecoder::default();
        dec.feed(&fixture::event(frame(json!([
            {"text":"partial"},
            {"thoughtSignature":"sig","functionCall":{"name":"one","args":{}}},
            {"functionCall":{"name":"two","willContinue":true}}
        ]))))
        .unwrap();
        if let Some(s) = reason {
            dec.feed(&fixture::event(json!({"candidates":[{"finishReason":s}]})))
                .unwrap();
        }
        if matches!(reason, None | Some("STOP")) {
            assert!(matches!(dec.finish(), Err(WireError::TruncatedStream(_))));
        } else {
            let resp = dec.finish().unwrap();
            assert_eq!(resp.stop, StopReason::MaxTokens);
            assert_eq!(resp.parts, vec![ContentPart::Text("partial".into())]);
        }
    }
}

#[test]
fn models_without_wire_call_ids_replay_without_ids() {
    let mut dec = GeminiDecoder::default();
    dec.feed(&fixture::event(frame(
        json!([{"functionCall":{"name":"one"}}]),
    )))
    .unwrap();
    dec.feed(&fixture::event(
        json!({"candidates":[{"finishReason":"STOP"}]}),
    ))
    .unwrap();
    let mut req = fixture::request("gemini");
    req.messages.push(Message {
        role: Role::Assistant,
        parts: dec.finish().unwrap().parts,
    });
    let val = encode_request(&req).unwrap();
    assert_eq!(
        val["contents"][1]["parts"][0],
        json!({"functionCall":{"name":"one","args":{}}})
    );
}

#[test]
fn thought_images_round_trip_as_opaque_parts() {
    let images = json!([
        {"thought":true,"inlineData":{"mimeType":"image/png","data":"AA=="},"thoughtSignature":"signed"},
        {"thought":true,"inlineData":{"mimeType":"image/png","data":"AQ=="}}
    ]);
    let mut req = fixture::request("gemini");
    let mut dec = GeminiDecoder::for_model(req.model.provider.clone(), &req.model.model.0);
    assert!(
        dec.feed(&fixture::event(frame(images.clone())))
            .unwrap()
            .is_empty()
    );
    dec.feed(&fixture::event(
        json!({"candidates":[{"finishReason":"STOP"}]}),
    ))
    .unwrap();
    let resp = dec.finish().unwrap();
    assert!(resp.parts[0].protects_prefix());
    for (part, want) in resp.parts.iter().zip(images.as_array().unwrap()) {
        assert!(
            matches!(part, ContentPart::Reasoning { text, sig: Some(sig), .. } if text.is_empty() && sig.payload == *want)
        );
    }
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    assert_eq!(
        encode_request(&req).unwrap()["contents"][1]["parts"],
        images
    );
}

#[test]
fn chat_replays_signed_fragments_as_one_answer_with_linked_tool_output() {
    let mut req = fixture::request("gemini");
    let mut dec = GeminiDecoder::for_model(req.model.provider.clone(), &req.model.model.0);
    dec.feed(&fixture::event(frame(json!([
        {"thought":true,"text":"private plan","thoughtSignature":"plan-sig"},
        {"text":"Read src/","thoughtSignature":"text-sig"},
        {"text":"main.rs"},
        {"functionCall":{"id":"call:1","name":"read","args":{"path":"src/main.rs"}},"thoughtSignature":"call-sig"}
    ])))).unwrap();
    dec.feed(&fixture::event(
        json!({"candidates":[{"finishReason":"STOP"}]}),
    ))
    .unwrap();
    req.messages.push(Message {
        role: Role::Assistant,
        parts: dec.finish().unwrap().parts,
    });
    req.messages.push(Message {
        role: Role::Tool,
        parts: vec![ContentPart::ToolResult {
            call_id: "call:1".into(),
            name: "read".into(),
            text: "fn main() {}".into(),
            images: vec![],
            is_error: false,
        }],
    });
    req.model.provider.0 = "local".into();
    req.model.model.0 = "chat".into();
    let body = crate::codec::chat::encode_request(&req, "max_tokens").unwrap();
    let messages = body["messages"].as_array().unwrap();
    let [.., answer, result] = messages.as_slice() else {
        panic!("missing replay")
    };
    assert_eq!(answer["content"], "Read src/main.rs");
    assert_eq!(answer["tool_calls"][0]["id"], "call_1");
    assert_eq!(result["tool_call_id"], "call_1");
    assert_eq!(result["content"], "fn main() {}");
    assert!(!body.to_string().contains("private plan"));
    assert!(!body.to_string().contains("-sig"));
}

#[test]
fn coalesces_unsigned_text_without_changing_signed_boundaries() {
    let mut req = fixture::request("gemini");
    let mut dec = GeminiDecoder::for_model(req.model.provider.clone(), &req.model.model.0);
    let ev = fixture::event(frame(json!([{"text":"x"}])));
    for _ in 0..5000 {
        assert_eq!(dec.feed(&ev).unwrap(), [StreamEvent::TextDelta("x".into())]);
    }
    dec.feed(&fixture::event(frame(json!([
        {"text":"a","thoughtSignature":"a-sig"}, {"text":"b","thoughtSignature":"b-sig"},
        {"text":"c"}, {"text":"d"},
    ]))))
    .unwrap();
    assert!(
        dec.feed(&fixture::event(
            json!({"candidates":[{"finishReason":"STOP"}]})
        ))
        .unwrap()
        .is_empty()
    );
    let resp = dec.finish().unwrap();
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    assert_eq!(
        encode_request(&req).unwrap()["contents"][1]["parts"],
        json!([
            {"text":"x".repeat(5000)},
            {"text":"a","thoughtSignature":"a-sig"}, {"text":"b","thoughtSignature":"b-sig"},
            {"text":"cd"}
        ])
    );
}

#[test]
fn rejects_ambiguous_or_duplicate_gemini_candidates() {
    for candidates in [
        json!([
            {"content":{"parts":[{"functionCall":{"id":"a","name":"one","args":{}}}]}},
            {"content":{"parts":[{"functionCall":{"id":"b","name":"two","args":{}}}]},"finishReason":"STOP"}
        ]),
        json!([
            {"index":0,"content":{"parts":[{"text":"a"}]}},
            {"index":0,"content":{"parts":[{"text":"b"}]}}
        ]),
        json!([{"index":"bad","content":{"parts":[{"text":"a"}]}}]),
    ] {
        let mut dec = GeminiDecoder::default();
        let err = dec
            .feed(&fixture::event(json!({"candidates": candidates})))
            .unwrap_err();
        assert!(matches!(err, WireError::Protocol(_)), "{err:?}");
    }

    // Explicit index 0 alongside index 1 ignores candidate 1.
    let mut dec = GeminiDecoder::default();
    dec.feed(&fixture::event(json!({
        "candidates": [
            {"index":0,"content":{"parts":[{"functionCall":{"id":"a","name":"one","args":{}}}]},"finishReason":"STOP"},
            {"index":1,"content":{"parts":[{"functionCall":{"id":"b","name":"two","args":{}}}]},"finishReason":"STOP"}
        ]
    })))
    .unwrap();
    let resp = dec.finish().unwrap();
    assert_eq!(resp.parts.len(), 1);
}
