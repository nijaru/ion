use super::*;
use crate::codec::tests as fixture;
use crate::{Message, Role, ToolSpec};

#[test]
fn only_changed_usage_is_progress() {
    let mut dec = ChatDecoder::new();
    for (usage, changed) in [
        (json!({}), false),
        (json!({"prompt_tokens":3}), true),
        (json!({}), false),
        (json!({"prompt_tokens":3}), false),
        (json!({"completion_tokens":1}), true),
    ] {
        let ev = fixture::event(json!({"choices":[],"usage":usage}));
        assert_eq!(
            matches!(dec.frame(&ev).unwrap(), Frame::Progress(_)),
            changed
        );
    }
    assert_eq!(dec.usage.unwrap().input, 3);
}

fn chunk(delta: Value) -> SseEvent {
    fixture::event(
        json!({"id":"chat_1","choices":[{"index":0,"delta":delta,"finish_reason":null}]}),
    )
}

fn stop(reason: &str) -> SseEvent {
    fixture::event(json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]}))
}

fn end() -> SseEvent {
    SseEvent {
        event: None,
        data: "[DONE]".into(),
    }
}

#[test]
fn malformed_intervening_frame_cannot_splice_valid_arguments() {
    for malformed in [
        fixture::event(json!({"choices": {"delta":{}}})),
        fixture::event(json!({"choices":[false]})),
        fixture::event(json!({"choices":[{"finish_reason":false}]})),
        chunk(json!({"tool_calls":{}})),
        chunk(json!({"tool_calls":[{"index":0,"function":{"arguments":7}}]})),
        chunk(
            json!({"tool_calls":[{"index":0,"function":{"arguments":"1"}}, {"index":1,"function":false}]}),
        ),
    ] {
        let mut dec = ChatDecoder::new();
        dec.feed(&chunk(json!({"tool_calls":[{"index":0,"id":"a","function":{"name":"run","arguments":"{\"x\":"}}]}))).unwrap();
        let err = dec.feed(&malformed).unwrap_err();
        assert!(matches!(err, WireError::Protocol(_)));
        assert_eq!(dec.calls[&0].raw, "{\"x\":");
        let last = chunk(json!({"tool_calls":[{"index":0,"function":{"arguments":"2}"}}]}));
        assert_eq!(dec.feed(&last), Err(err.clone()));
        assert_eq!(dec.finish(), Err(err));
    }
}

#[test]
fn optional_null_fields_do_not_break_argument_continuations() {
    let mut dec = ChatDecoder::new();
    dec.feed(&chunk(
        json!({"tool_calls":[{"index":0,"id":"a","function":{"name":"run","arguments":"{"}}]}),
    ))
    .unwrap();
    for frame in [
        fixture::event(json!({"choices":null,"usage":null})),
        chunk(json!({"content":null,"tool_calls":null})),
        chunk(json!({"tool_calls":[{"index":0,"function":{"arguments":null}}]})),
    ] {
        assert!(dec.feed(&frame).unwrap().is_empty());
    }
    dec.feed(&chunk(
        json!({"tool_calls":[{"index":0,"function":{"arguments":"}"}}]}),
    ))
    .unwrap();
    dec.feed(&stop("tool_calls")).unwrap();
    assert!(
        matches!(&dec.finish().unwrap().parts[..], [ContentPart::ToolCall { args, .. }] if args == &json!({}))
    );
}

#[test]
fn tool_arguments_reserve_replay_envelope_depth() {
    for depth in [63, 64, 125] {
        let raw = format!("{{\"a\":{}0{}}}", "[".repeat(depth), "]".repeat(depth));
        let mut dec = ChatDecoder::new();
        dec.feed(&chunk(
            json!({"tool_calls":[{"index":0,"id":"a","function":{"name":"run","arguments":raw}}]}),
        ))
        .unwrap();
        dec.feed(&stop("tool_calls")).unwrap();
        assert_eq!(dec.finish().is_ok(), depth == 63);
    }
}

#[test]
fn tool_fragments_cannot_cross_response_or_model_boundaries() {
    for (id, model, valid) in [
        ("other", "resolved", false),
        ("first", "other", false),
        ("first", "resolved", true),
    ] {
        let mut dec = ChatDecoder::for_model(ProviderId("local".into()), "alias");
        dec.feed(&fixture::event(
            json!({"id":"first","model":"resolved","choices":[{"delta":{
                "tool_calls":[{"index":0,"id":"a","function":{"name":"run","arguments":"{"}}]
            }}]}),
        ))
        .unwrap();
        let next = dec.feed(&fixture::event(
            json!({"id":id,"model":model,"choices":[{"delta":{
                "tool_calls":[{"index":0,"function":{"arguments":"}"}}]
            }}]}),
        ));
        if valid {
            next.unwrap();
            dec.feed(&stop("tool_calls")).unwrap();
            assert_eq!(dec.finish().unwrap().stop, StopReason::ToolUse);
        } else {
            let err = next.unwrap_err();
            assert!(matches!(err, WireError::Protocol(_)));
            assert_eq!(dec.finish().unwrap_err(), err);
        }
    }
}

#[test]
fn error_finish_discards_partial_output_and_stays_retryable() {
    for reason in ["error", "network_error"] {
        let mut dec = ChatDecoder::new();
        dec.feed(&chunk(json!({"content":"partial"}))).unwrap();
        let err = dec.feed(&stop(reason)).unwrap_err();
        assert!(err.is_retryable());
        assert_eq!(dec.finish().unwrap_err(), err);
    }

    let mut dec = ChatDecoder::new();
    dec.feed(&stop("content_filter")).unwrap();
    assert_eq!(dec.finish().unwrap().stop, StopReason::ContentFilter);
}

#[test]
fn openrouter_retries_only_empty_malformed_stops() {
    let finish = fixture::event(json!({"choices":[{
        "delta":{}, "finish_reason":"stop", "native_finish_reason":"malformed_response"
    }]}));
    for (provider, delta, expected) in [
        (
            "openrouter",
            json!({"reasoning":"thinking","content":"  "}),
            None,
        ),
        ("other", json!({}), Some(StopReason::EndTurn)),
        (
            "openrouter",
            json!({"content":"answer"}),
            Some(StopReason::EndTurn),
        ),
        (
            "openrouter",
            json!({"tool_calls":[{"index":0,"id":"a","function":{"name":"one","arguments":"{}"}}]}),
            Some(StopReason::ToolUse),
        ),
    ] {
        let mut dec = ChatDecoder::with_provider(ProviderId(provider.into()));
        dec.feed(&chunk(delta)).unwrap();
        let result = dec.feed(&finish).and_then(|_| dec.finish());
        match expected {
            Some(stop) => assert_eq!(result.unwrap().stop, stop),
            None => assert!(result.unwrap_err().is_retryable()),
        }
    }
}

#[test]
fn chat_routes_encode_their_own_reasoning_controls() {
    for provider in ["deepseek", "xiaomi", "openrouter", "local"] {
        let mut req = fixture::request(provider);
        req.messages.push(Message {
            role: Role::Assistant,
            parts: vec![ContentPart::Text("answer".into())],
        });
        let high = encode_request(&req, "max_tokens").unwrap();
        req.effort = Some(Effort::Off);
        let off = encode_request(&req, "max_tokens").unwrap();
        assert!(off.get("reasoning_effort").is_none());
        if matches!(provider, "xiaomi" | "deepseek") {
            assert_eq!(high["thinking"]["type"], "enabled");
            assert_eq!(off["thinking"]["type"], "disabled");
            assert_eq!(high["messages"][2]["reasoning_content"], "");
        } else {
            assert!(high.get("thinking").is_none());
        }
        if provider == "openrouter" {
            assert_eq!(high["reasoning"]["effort"], "high");
            assert_eq!(off["reasoning"]["effort"], "none");
        }
        assert_eq!(
            high.get("reasoning_effort").is_some(),
            matches!(provider, "local" | "deepseek")
        );
    }
}

#[test]
fn encodes_both_token_fields_and_tools() {
    let mut req = fixture::request("openai");
    req.tools.push(ToolSpec {
        name: "one".into(),
        description: "One".into(),
        schema: json!({"type":"object"}),
    });
    req.messages.push(Message {
        role: Role::Assistant,
        parts: vec![ContentPart::ToolCall {
            id: "a".into(),
            name: "one".into(),
            args: json!({"x":1}),
            replay: None,
        }],
    });
    for field in ["max_tokens", "max_completion_tokens"] {
        let val = encode_request(&req, field).unwrap();
        assert_eq!(val[field], 100);
        assert_eq!(val["messages"][0]["role"], "system");
        assert_eq!(
            val["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{\"x\":1}"
        );
        assert_eq!(val["tools"][0]["function"]["parameters"]["type"], "object");
        assert_eq!(val["stream_options"]["include_usage"], true);
    }
    assert!(matches!(
        encode_request(&req, "stream"),
        Err(WireError::InvalidRequest(_))
    ));
}

#[test]
fn puts_images_after_parallel_tool_replies() {
    let mut req = fixture::request("openai");
    for (id, data) in [("a", "AA=="), ("b", "AQ==")] {
        req.messages.push(Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: id.into(),
                name: "one".into(),
                text: "result".into(),
                images: vec![ImageData {
                    media_type: "image/png".into(),
                    data_b64: data.into(),
                }],
                is_error: false,
            }],
        });
    }
    let val = encode_request(&req, "max_completion_tokens").unwrap();
    assert_eq!(val["messages"][2]["tool_call_id"], "a");
    assert_eq!(val["messages"][3]["tool_call_id"], "b");
    assert_eq!(val["messages"][4]["role"], "user");
    let media = &val["messages"][4]["content"];
    assert_eq!(media[0]["text"], "Images from tool call a:");
    assert_eq!(media[1]["image_url"]["url"], "data:image/png;base64,AA==");
    assert_eq!(media[2]["text"], "Images from tool call b:");
    assert_eq!(media[3]["image_url"]["url"], "data:image/png;base64,AQ==");
}

#[test]
fn usage_trailers_may_repeat_the_finished_choice_but_not_change_it() {
    for reason in [json!(null), json!("stop")] {
        let mut dec = ChatDecoder::new();
        dec.feed(&chunk(json!({"content":"answer"}))).unwrap();
        dec.feed(&stop("stop")).unwrap();
        let trailer = fixture::event(json!({
            "choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":reason}],
            "usage":{"prompt_tokens":16,"completion_tokens":6}
        }));
        assert!(matches!(dec.frame(&trailer).unwrap(), Frame::Progress(out) if out.is_empty()));
        assert!(matches!(dec.frame(&trailer).unwrap(), Frame::Ignored));
        let resp = dec.finish().unwrap();
        assert_eq!(resp.usage.unwrap().output, 6);
        assert_eq!(resp.parts, [ContentPart::Text("answer".into())]);
    }
    for (delta, reason) in [
        (json!({"content":"late"}), "stop"),
        (json!({"tool_calls":[{}]}), "stop"),
        (json!({"function_call":{"name":"write"}}), "stop"),
        (json!({"reasoning":"late"}), "stop"),
        (json!({"role":"user"}), "stop"),
        (json!({}), "length"),
    ] {
        let mut dec = ChatDecoder::new();
        dec.feed(&stop("stop")).unwrap();
        let trailer = fixture::event(
            json!({"choices":[{"delta":delta,"finish_reason":reason}],"usage":{"completion_tokens":6}}),
        );
        assert!(matches!(dec.feed(&trailer), Err(WireError::Protocol(_))));
    }
}

#[test]
fn ambiguous_choices_cannot_assemble_a_tool_call() {
    let first = json!({"index":0,"delta":{"tool_calls":[{"index":0,"id":"a",
        "function":{"name":"read","arguments":"{\"path\":\""}}]}});
    let rest = json!({"delta":{"tool_calls":[{"index":0,"function":{"arguments":"other\"}"}}]},
        "finish_reason":"tool_calls"});
    for index in [
        None,
        Some(json!(0)),
        Some(json!(-1)),
        Some(json!("0")),
        Some(Value::Null),
    ] {
        let mut second = rest.clone();
        if let Some(index) = index {
            second["index"] = index;
        }
        let mut dec = ChatDecoder::new();
        let frame = fixture::event(json!({"choices":[first, second]}));
        let result = dec.feed(&frame).and_then(|_| dec.finish());
        assert!(matches!(result, Err(WireError::Protocol(_))), "{result:?}");
    }
}

#[test]
fn choice_usage_is_a_fallback_for_the_selected_choice_only() {
    let mut dec = ChatDecoder::new();
    dec.feed(&fixture::event(json!({"choices":[
        {"index":1,"usage":{"completion_tokens":99}},
        {"index":0,"delta":{"content":"ok"},"finish_reason":"stop","usage":{"completion_tokens":5}}
    ]})))
    .unwrap();
    assert_eq!(dec.finish().unwrap().usage.unwrap().output, 5);

    let mut dec = ChatDecoder::new();
    dec.feed(&stop("stop")).unwrap();
    dec.feed(&fixture::event(json!({
        "usage":{"completion_tokens":6},
        "choices":[{"finish_reason":"stop","usage":{"completion_tokens":5},
            "delta":{"function_call":{"name":null,"arguments":""}}}]
    })))
    .unwrap();
    assert_eq!(dec.finish().unwrap().usage.unwrap().output, 6);
}

#[test]
fn streams_interleaved_tool_calls_and_late_usage() {
    let mut dec = ChatDecoder::new();
    assert_eq!(
        dec.feed(&chunk(json!({"content":"hello"}))).unwrap(),
        vec![StreamEvent::TextDelta("hello".into())]
    );
    for tool in [
        json!({"index":0,"id":"a","function":{"name":"one","arguments":"{\"x\":"}}),
        json!({"index":1,"id":"b","function":{"name":"two","arguments":"{}"}}),
        json!({"index":0,"function":{"arguments":"1}"}}),
    ] {
        assert!(matches!(
            dec.feed(&chunk(json!({"tool_calls":[tool]})))
                .unwrap()
                .as_slice(),
            [StreamEvent::ToolCallDelta { .. }]
        ));
    }
    assert!(dec.feed(&stop("tool_calls")).unwrap().is_empty());
    dec.feed(&fixture::event(
        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,
        "prompt_tokens_details":{"cached_tokens":8,"cache_write_tokens":1}}}),
    ))
    .unwrap();
    let out = dec.feed(&end()).unwrap();
    let resp = fixture::done(out);
    assert!(matches!(dec.finish(), Err(WireError::Protocol(_))));
    assert_eq!(resp.stop, StopReason::ToolUse);
    assert_eq!(
        resp.usage.unwrap(),
        Usage {
            input: 10,
            output: 5,
            cache_read: 8,
            cache_write: 1
        }
    );
    assert_eq!(resp.response_id.as_deref(), Some("chat_1"));
    assert!(
        matches!(&resp.parts[1], ContentPart::ToolCall { id, args, .. } if id == "a" && args == &json!({"x":1}))
    );
    assert!(matches!(&resp.parts[2], ContentPart::ToolCall { id, .. } if id == "b"));
}

#[test]
fn binds_buffered_arguments_once_when_the_call_id_arrives() {
    let mut dec = ChatDecoder::new();
    let tool = |v| chunk(json!({"tool_calls":[v]}));
    let first = tool(json!({"index":0,"function":{"name":"read","arguments":"{"}}));
    assert!(matches!(dec.frame(&first).unwrap(), Frame::Progress(events) if events.is_empty()));
    assert_eq!(
        dec.feed(&tool(
            json!({"index":0,"id":"a","function":{"name":"read","arguments":"\"x\":"}})
        ))
        .unwrap(),
        [delta("a", Some("read"), "{\"x\":")]
    );
    assert_eq!(
        dec.feed(&tool(
            json!({"index":0,"id":"","function":{"name":"read","arguments":"1}"}})
        ))
        .unwrap(),
        [delta("a", None, "1}")]
    );
    dec.feed(&stop("tool_calls")).unwrap();
    let resp = fixture::done(dec.feed(&end()).unwrap());
    assert!(
        matches!(&resp.parts[..], [ContentPart::ToolCall { id, name, args, .. }]
        if id == "a" && name == "read" && args == &json!({"x":1}))
    );

    let mut dec = ChatDecoder::new();
    dec.feed(&tool(
        json!({"index":0,"function":{"name":"read","arguments":"{}"}}),
    ))
    .unwrap();
    dec.feed(&stop("tool_calls")).unwrap();
    assert!(matches!(dec.feed(&end()), Err(WireError::Protocol(_))));
}

#[test]
fn refuses_malformed_duplicate_and_truncated_calls() {
    let call = |i, raw| json!({"index":i,"id":"a","function":{"name":"one","arguments":raw}});
    for vals in [
        json!([call(0, "{")]),
        json!([call(0, "[]")]),
        json!([call(0, "{}"), call(1, "{}")]),
    ] {
        let mut dec = ChatDecoder::new();
        dec.feed(&chunk(json!({"tool_calls":vals}))).unwrap();
        dec.feed(&stop("tool_calls")).unwrap();
        assert!(matches!(dec.feed(&end()), Err(WireError::Protocol(_))));
    }
    let mut dec = ChatDecoder::new();
    dec.feed(&chunk(json!({"tool_calls":[call(0, "{}")]})))
        .unwrap();
    assert!(matches!(dec.finish(), Err(WireError::TruncatedStream(_))));
}

#[test]
fn token_limit_keeps_only_public_text() {
    for raw in ["{", "{}"] {
        let mut dec = ChatDecoder::new();
        dec.feed(&chunk(
            json!({"content":"partial","reasoning":"private","tool_calls":[
                {"index":0,"id":"a","function":{"name":"write","arguments":raw}}
            ]}),
        ))
        .unwrap();
        dec.feed(&stop("length")).unwrap();
        let resp = dec.finish().unwrap();
        assert_eq!(resp.stop, StopReason::MaxTokens);
        assert_eq!(resp.parts, vec![ContentPart::Text("partial".into())]);
    }
}

#[test]
fn replays_assistant_reasoning_and_ignores_empty_deltas() {
    let mut req = fixture::request("llama.cpp");
    let mut dec = ChatDecoder::for_model(req.model.provider.clone(), &req.model.model.0);
    let empty =
        fixture::event(json!({"choices":[{"delta":{"content":"","reasoning_content":""}}]}));
    for _ in 0..5000 {
        assert!(dec.feed(&empty).unwrap().is_empty());
    }
    let out = dec
        .feed(&fixture::event(
            json!({"choices":[{"delta":{"reasoning_content":"plan"}}]}),
        ))
        .unwrap();
    assert_eq!(out, [StreamEvent::ReasoningDelta("plan".into())]);
    let out = dec.feed(&fixture::event(json!({"choices":[{"delta":{"reasoning_content":"","content":"answer"},"finish_reason":"stop"}]}))).unwrap();
    assert_eq!(out, [StreamEvent::TextDelta("answer".into())]);
    let resp = dec.finish().unwrap();
    assert_eq!(
        resp.parts,
        [
            ContentPart::Reasoning {
                text: "plan".into(),
                sig: None,
                source: Some(ReplaySource {
                    scope: None,
                    model: req.model.clone(),
                    api: Some(WireFormat::ChatCompletions)
                }),
            },
            ContentPart::Text("answer".into()),
        ]
    );
    req.messages.push(crate::Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    let val = encode_request(&req, "max_tokens").unwrap();
    assert_eq!(
        val["messages"][2],
        json!({"role":"assistant","reasoning_content":"plan","content":"answer"})
    );
}

#[test]
fn openrouter_details_replay_once_in_order_on_the_original_route() {
    let mut req = fixture::request("openrouter");
    let mut dec = ChatDecoder::for_model(req.model.provider.clone(), &req.model.model.0);
    let encrypted = json!({"type":"reasoning.encrypted","data":"opaque","id":"e","index":5,"extra":{"keep":true}});
    dec.feed(&chunk(json!({"reasoning":"private", "reasoning_details":[
        {"type":"reasoning.text","index":2,"id":"a","text":"pl"},
        {"type":"reasoning.text","index":3,"id":"b","text":"other","signature":"B"}
    ]})))
    .unwrap();
    for fragment in [
        json!({"type":"reasoning.text","index":2,"text":"an"}),
        json!({"type":"reasoning.text","index":2,"signature":"A","format":"anthropic-claude-v1"}),
        encrypted.clone(),
        json!({"type":"reasoning.summary","summary":"sum","id":"one"}),
        json!({"type":"reasoning.summary","summary":"mary","id":"one"}),
        json!({"type":"reasoning.summary","summary":"next","id":"two"}),
    ] {
        let event = chunk(json!({"reasoning_details":[fragment]}));
        assert!(matches!(dec.frame(&event).unwrap(), Frame::Progress(events) if events.is_empty()));
    }
    dec.feed(&chunk(
        json!({"tool_calls":[{"index":0,"id":"c","function":{"name":"read","arguments":"{}"}}]}),
    ))
    .unwrap();
    dec.feed(&stop("tool_calls")).unwrap();
    let mut resp = dec.finish().unwrap();
    let source = ReplaySource {
        scope: Some(crate::ReplayScope::new("endpoint", Some("account"))),
        model: req.model.clone(),
        api: Some(WireFormat::ChatCompletions),
    };
    resp.bind_replay(&source);
    assert!(resp.parts[0].protects_prefix());
    assert!(source.accepts(&resp.parts[0]));
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    let out = encode_request(&req, "max_tokens").unwrap();
    let msg = &out["messages"][2];
    assert_eq!(msg["tool_calls"][0]["id"], "c");
    assert!(msg.get("reasoning").is_none());
    assert_eq!(
        msg["reasoning_details"],
        json!([
            {"type":"reasoning.text","index":2,"id":"a","text":"plan","signature":"A","format":"anthropic-claude-v1"},
            {"type":"reasoning.text","index":3,"id":"b","text":"other","signature":"B"},
            encrypted,
            {"type":"reasoning.summary","summary":"summary","id":"one"},
            {"type":"reasoning.summary","summary":"next","id":"two"},
        ])
    );
    #[cfg(feature = "http")]
    for (route, account) in [("other", "account"), ("endpoint", "other")] {
        let target = ReplaySource {
            scope: Some(crate::ReplayScope::new(route, Some(account))),
            ..source.clone()
        };
        let out = encode_request(&req.for_transport(&target), "max_tokens").unwrap();
        assert_eq!(out["messages"][2]["tool_calls"], msg["tool_calls"]);
        assert!(out["messages"][2].get("reasoning_details").is_none());
        assert!(!out.to_string().contains("private"));
    }
    req.model.model.0.push_str("-other");
    let out = encode_request(&req, "max_tokens").unwrap();
    assert!(out["messages"][2].get("reasoning_details").is_none());
}

#[test]
fn openrouter_replays_standalone_signatures_with_empty_text() {
    let mut req = fixture::request("openrouter");
    let mut dec = ChatDecoder::for_model(req.model.provider.clone(), &req.model.model.0);
    dec.feed(&chunk(json!({"reasoning_details":[
        {"type":"reasoning.text","signature":"A","index":0},
        {"type":"reasoning.text","signature":"B","text":null,"index":1},
        {"type":"reasoning.summary","signature":"invalid"},
        {"type":"reasoning.encrypted","data":null,"signature":"invalid"}
    ]})))
    .unwrap();
    dec.feed(&chunk(json!({"content":"done"}))).unwrap();
    dec.feed(&stop("stop")).unwrap();
    let mut resp = dec.finish().unwrap();
    resp.bind_replay(&ReplaySource {
        scope: Some(crate::ReplayScope::new("endpoint", None)),
        model: req.model.clone(),
        api: Some(WireFormat::ChatCompletions),
    });
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    let out = encode_request(&req, "max_tokens").unwrap();
    assert_eq!(
        out["messages"][2]["reasoning_details"],
        json!([
            {"type":"reasoning.text","text":"","signature":"A","index":0},
            {"type":"reasoning.text","text":"","signature":"B","index":1}
        ])
    );
}

#[test]
fn details_are_bounded_and_only_opaque_material_protects_history() {
    let frame = |detail| chunk(json!({"reasoning_details":[detail]}));
    for (detail, protected) in [
        (json!({"type":"reasoning.text","text":"plain"}), false),
        (json!({"type":"reasoning.summary","summary":"plain"}), false),
        (json!({"type":"reasoning.text","signature":"signed"}), true),
        (json!({"type":"reasoning.encrypted","data":"opaque"}), true),
    ] {
        let mut dec = ChatDecoder::for_model(ProviderId("openrouter".into()), "model");
        dec.feed(&frame(detail)).unwrap();
        dec.feed(&stop("stop")).unwrap();
        assert_eq!(dec.finish().unwrap().parts[0].protects_prefix(), protected);
    }
    let mut dec = ChatDecoder::new();
    for detail in [
        json!({"type":"reasoning.text","text":""}),
        json!({"type":"other","data":"ignore"}),
    ] {
        assert!(matches!(dec.frame(&frame(detail)).unwrap(), Frame::Ignored));
    }
    let event = frame(json!({"type":"reasoning.encrypted","data":"opaque"}));
    for _ in 0..budget::MAX_PARTS {
        dec.feed(&event).unwrap();
    }
    assert!(matches!(dec.feed(&event), Err(WireError::Protocol(_))));
    let mut dec = ChatDecoder::new();
    dec.budget.add(0, budget::MAX_BYTES - 10).unwrap();
    assert!(matches!(dec.feed(&event), Err(WireError::Protocol(_))));
}

#[test]
fn parallel_calls_can_resume_in_reverse_order_across_frames() {
    let mut dec = ChatDecoder::new();
    for calls in [
        json!([{"index":0,"id":"a","function":{"name":"read","arguments":"{"}},
               {"index":1,"id":"b","function":{"name":"read","arguments":"{"}}]),
        json!([{"index":1,"function":{"arguments":"\"path\":\"b\"}"}},
               {"index":0,"function":{"arguments":"\"path\":\"a\"}"}}]),
    ] {
        dec.feed(&chunk(json!({"tool_calls":calls}))).unwrap();
    }
    dec.feed(&stop("tool_calls")).unwrap();
    let resp = dec.finish().unwrap();
    assert_eq!(resp.parts.len(), 2);
    for (part, expected) in resp.parts.iter().zip(["a", "b"]) {
        assert!(
            matches!(part, ContentPart::ToolCall { id, args, .. } if id == expected && args["path"] == expected)
        );
    }
}

#[test]
fn refusal_is_visible_but_cannot_be_followed_by_a_tool_call() {
    let refusal =
        chunk(json!({"role":null,"refusal":"No.","function_call":{"arguments":"","name":null}}));
    let mut dec = ChatDecoder::new();
    dec.feed(&refusal).unwrap();
    dec.feed(&stop("stop")).unwrap();
    assert_eq!(
        dec.finish().unwrap().parts,
        [ContentPart::Text("No.".into())]
    );

    let mut dec = ChatDecoder::new();
    dec.feed(&refusal).unwrap();
    let call = chunk(
        json!({"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":"{}"}}]}),
    );
    assert!(matches!(dec.feed(&call), Err(WireError::Protocol(_))));
}

#[test]
fn invalid_assistant_deltas_cannot_be_silently_skipped() {
    for delta in [
        json!([]),
        json!({"role":"user"}),
        json!({"refusal":true}),
        json!({"content":{}}),
        json!({"function_call":{"name":"write"}}),
    ] {
        let mut dec = ChatDecoder::new();
        assert!(matches!(
            dec.feed(&chunk(delta)),
            Err(WireError::Protocol(_))
        ));
    }
}

#[test]
fn rejects_ambiguous_or_malformed_tool_deltas() {
    for calls in [
        json!([{"index":0,"id":"a","function":{"name":"read","arguments":"{"}},
               {"index":0,"function":{"arguments":"}"}}]),
        json!([{"index":0,"type":false}]),
        json!([{"index":0,"function":[]}]),
        json!([{"index":0,"function":{"arguments":{}}}]),
        json!([{"index":0,"function":{"name":1}}]),
    ] {
        let mut dec = ChatDecoder::new();
        let err = dec.feed(&chunk(json!({"tool_calls":calls}))).unwrap_err();
        assert!(matches!(err, WireError::Protocol(_)));
        assert_eq!(dec.finish().unwrap_err(), err);
    }
}

#[test]
fn limits_call_id_bytes_and_ignores_repeated_metadata() {
    let start = |id: &str| {
        fixture::event(json!({
            "choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":"f"}}]}}]
        }))
    };
    let id = "é".repeat(MAX_CALL_ID / 2);
    let mut dec = ChatDecoder::new();
    let err = dec.feed(&start(&format!("{id}x"))).unwrap_err();
    assert!(matches!(err, WireError::Protocol(s) if s.contains("call ID")));

    let mut dec = ChatDecoder::new();
    dec.feed(&start(&id)).unwrap();
    assert!(matches!(dec.frame(&start(&id)).unwrap(), Frame::Ignored));
    let empty = chunk(json!({"tool_calls":[{"index":0,"function":{"arguments":""}}]}));
    assert!(matches!(dec.frame(&empty).unwrap(), Frame::Ignored));
}

#[test]
fn queued_deltas_include_event_storage_in_the_frame_budget() {
    let mut events = Events::default();
    events
        .push(budget::MAX_BYTES - 4 * size_of::<StreamEvent>(), || {
            StreamEvent::TextDelta(String::new())
        })
        .unwrap();
    let err = events
        .push(1, || panic!("over-budget delta allocated"))
        .unwrap_err();
    assert!(matches!(err, WireError::Protocol(s) if s.contains("queued")));
}
