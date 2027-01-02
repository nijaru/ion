use super::*;
use crate::codec::tests as fixture;
use crate::{Message, ToolSpec};

fn start(i: u64, block: Value) -> Value {
    json!({"type":"content_block_start","index":i,"content_block":block})
}

fn update(i: u64, delta: Value) -> Value {
    json!({"type":"content_block_delta","index":i,"delta":delta})
}

fn close(i: u64) -> Value {
    json!({"type":"content_block_stop","index":i})
}

#[test]
fn rejects_mid_output_fallback() {
    let mut dec = AnthropicDecoder::default();
    for val in [
        json!({"type":"message_start","message":{}}),
        start(0, json!({"type":"text","text":"partial"})),
        close(0),
    ] {
        dec.feed(&fixture::event(val)).unwrap();
    }
    let err = dec
        .feed(&fixture::event(start(1, json!({"type":"fallback"}))))
        .unwrap_err();
    assert!(matches!(&err, WireError::Protocol(msg) if msg.contains("fallback")));
    assert_eq!(dec.finish().unwrap_err(), err);
}

#[test]
fn replays_unsigned_thinking_as_text() {
    let mut req = fixture::request("anthropic");
    let mut dec = AnthropicDecoder::for_model(req.model.provider.clone(), &req.model.model.0);
    for val in [
        json!({"type":"message_start","message":{}}),
        start(
            0,
            json!({"type":"thinking","thinking":"plan","signature":""}),
        ),
        close(0),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
    ] {
        dec.feed(&fixture::event(val)).unwrap();
    }
    let resp = fixture::done(
        dec.feed(&fixture::event(json!({"type":"message_stop"})))
            .unwrap(),
    );
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    let val = encode_request(&req).unwrap();
    assert_eq!(
        val["messages"][1]["content"][0],
        json!({"type":"text","text":"plan"})
    );
}

#[test]
fn malformed_usage_is_not_an_absent_counter() {
    for usage in [
        json!({"input_tokens":-1}),
        json!({"output_tokens":"1"}),
        json!({"cache_read_input_tokens":false}),
        json!({"cache_creation_input_tokens":-1}),
    ] {
        let mut dec = AnthropicDecoder::default();
        let start = |usage: Value| {
            fixture::event(json!({"type":"message_start","message":{"usage":usage}}))
        };
        assert!(matches!(
            dec.feed(&start(usage.clone())),
            Err(WireError::Protocol(_))
        ));
        let mut dec = AnthropicDecoder::default();
        dec.feed(&start(json!({"input_tokens":7}))).unwrap();
        let result = dec.feed(&fixture::event(
            json!({"type":"message_delta","delta":{},"usage":usage}),
        ));
        assert!(matches!(result, Err(WireError::Protocol(_))), "{usage}");
    }
}

#[test]
fn decodes_blocks_with_parallel_calls_and_cumulative_usage() {
    let mut req = fixture::request("anthropic");
    let mut dec = AnthropicDecoder::for_model(req.model.provider.clone(), &req.model.model.0);
    let mut out = Vec::new();
    for val in [
        json!({"type":"message_start","message":{"id":"m","usage":{"input_tokens":3,"output_tokens":1,"cache_creation_input_tokens":9,"cache_read_input_tokens":7}}}),
        start(0, json!({"type":"thinking","thinking":""})),
        update(0, json!({"type":"thinking_delta","thinking":"plan"})),
        update(0, json!({"type":"signature_delta","signature":"signed"})),
        close(0),
        start(1, json!({"type":"text","text":""})),
        update(1, json!({"type":"text_delta","text":"hi"})),
        close(1),
        start(
            2,
            json!({"type":"tool_use","id":"a","name":"one","input":{}}),
        ),
        start(
            3,
            json!({"type":"tool_use","id":"b","name":"two","input":{}}),
        ),
        update(
            2,
            json!({"type":"input_json_delta","partial_json":"{\"x\":"}),
        ),
        update(3, json!({"type":"input_json_delta","partial_json":"{}"})),
        close(3),
        update(2, json!({"type":"input_json_delta","partial_json":"1}"})),
        close(2),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":null,"output_tokens":8}}),
        json!({"type":"message_stop"}),
    ] {
        out.extend(dec.feed(&fixture::event(val)).unwrap());
    }

    assert_eq!(
        out.first(),
        Some(&StreamEvent::ReasoningDelta("plan".into()))
    );
    assert_eq!(out.get(1), Some(&StreamEvent::TextDelta("hi".into())));
    let resp = fixture::done(out);
    assert_eq!(resp.stop, StopReason::ToolUse);
    assert_eq!(
        resp.usage.unwrap(),
        Usage {
            input: 19,
            output: 8,
            cache_read: 7,
            cache_write: 9
        }
    );
    assert!(resp.parts[0].protects_prefix());
    assert!(
        matches!(&resp.parts[2], ContentPart::ToolCall { id, args, .. } if id == "a" && args == &json!({"x":1}))
    );
    assert!(matches!(&resp.parts[3], ContentPart::ToolCall { id, .. } if id == "b"));

    req.system.push("more".into());
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    req.messages.push(Message {
        role: Role::Tool,
        parts: vec![ContentPart::ToolResult {
            call_id: "a".into(),
            name: "one".into(),
            text: "failed".into(),
            images: vec![ImageData {
                media_type: "image/png".into(),
                data_b64: "AA==".into(),
            }],
            is_error: true,
        }],
    });
    req.messages.push(Message {
        role: Role::Tool,
        parts: vec![ContentPart::ToolResult {
            call_id: "b".into(),
            name: "two".into(),
            text: "ok".into(),
            images: vec![],
            is_error: false,
        }],
    });
    req.tools.push(ToolSpec {
        name: "one".into(),
        description: "One".into(),
        schema: json!({"type":"object"}),
    });
    let val = encode_request(&req).unwrap();
    assert_eq!(val["system"][1]["cache_control"]["type"], "ephemeral");
    assert_eq!(
        val["messages"][1]["content"][0],
        json!({"type":"thinking","thinking":"plan","signature":"signed"})
    );
    assert_eq!(array(&val["messages"]).len(), 3);
    assert_eq!(val["messages"][2]["role"], "user");
    assert_eq!(val["messages"][2]["content"][1]["tool_use_id"], "b");
    assert_eq!(val["messages"][2]["content"][0]["tool_use_id"], "a");
    assert_eq!(
        val["messages"][2]["content"][3]["source"]["media_type"],
        "image/png"
    );
    assert_eq!(val["tools"][0]["input_schema"]["type"], "object");
    req.tool_history = Some(vec![crate::ToolPeriod {
        through: 1,
        disabled: vec!["one".into()],
        ..Default::default()
    }]);
    assert!(encode_request(&req).is_err());
    req.tools.push(ToolSpec {
        name: "two".into(),
        description: "Two".into(),
        schema: json!({"type":"object"}),
    });
    let inline = encode_request(&req).unwrap();
    assert_eq!(
        inline["messages"].as_array().unwrap()[..3],
        val["messages"].as_array().unwrap()[..]
    );
    assert_eq!(
        inline["messages"][3]["content"][0],
        json!({
            "type":"tool_addition","tool":{"type":"tool_reference","name":"one"}
        })
    );
    let mut changed = req.clone();
    changed.settings_history = Some(crate::SettingsHistory {
        systems: vec![(1, req.system.clone())],
        efforts: vec![],
    });
    changed.system = vec!["reloaded".into()];
    let combined = encode_request(&changed).unwrap();
    assert_eq!(
        combined["messages"].as_array().unwrap()[..3],
        val["messages"].as_array().unwrap()[..]
    );
    assert_eq!(
        combined["messages"][3]["content"][0],
        inline["messages"][3]["content"][0]
    );
    assert!(
        combined["messages"][3]["content"][1]["text"]
            .as_str()
            .unwrap()
            .ends_with("reloaded")
    );
    req.tool_history.as_mut().unwrap()[0].disabled = vec!["missing".into()];
    assert!(encode_request(&req).is_err());
    req.tools.pop();
    req.tool_history = Some(vec![]);
    let active = encode_request(&req).unwrap();
    assert_eq!(active["tools"][1]["defer_loading"], true);
    req.inactive_tools = std::mem::take(&mut req.tools);
    req.tool_history = Some(vec![crate::ToolPeriod {
        through: 1,
        disabled: vec![],
        ..Default::default()
    }]);
    let disabled = encode_request(&req).unwrap();
    assert_eq!(active["tools"], disabled["tools"]);
    assert_eq!(
        disabled["messages"][3]["content"][0]["type"],
        "tool_removal"
    );
    req.tool_history = None;
    req.tools = std::mem::take(&mut req.inactive_tools);
    req.model.model.0 = "other-model".into();
    let val = encode_request(&req).unwrap();
    assert_eq!(
        val["messages"][1]["content"][0],
        json!({"type":"text","text":"hi"})
    );
    assert_eq!(val["messages"][1]["content"][1]["id"], "a");
    assert_eq!(val["messages"][2]["content"][0]["tool_use_id"], "a");
    assert!(!val.to_string().contains("plan"));
}

#[test]
fn rejects_malformed_duplicate_and_unclosed_calls() {
    let make = || {
        let mut dec = AnthropicDecoder::default();
        dec.feed(&fixture::event(json!({"type":"message_start"})))
            .unwrap();
        dec.feed(&fixture::event(start(
            0,
            json!({"type":"tool_use","id":"a","name":"one","input":{}}),
        )))
        .unwrap();
        dec
    };
    let mut dec = make();
    dec.feed(&fixture::event(update(
        0,
        json!({"type":"input_json_delta","partial_json":"{\"a\":]"}),
    )))
    .unwrap();
    let err = dec.feed(&fixture::event(close(0))).unwrap_err();
    assert!(matches!(err, WireError::Protocol(_)));
    assert_eq!(dec.feed(&fixture::event(close(0))), Err(err.clone()));
    assert_eq!(dec.finish(), Err(err));
    let mut dec = make();
    assert!(matches!(
        dec.feed(&fixture::event(start(
            1,
            json!({"type":"tool_use","id":"a","name":"two","input":{}})
        ))),
        Err(WireError::Protocol(_))
    ));
    for terminal in [false, true] {
        let mut dec = make();
        dec.feed(&fixture::event(
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}}),
        ))
        .unwrap();
        if terminal {
            let out = dec
                .feed(&fixture::event(json!({"type":"message_stop"})))
                .unwrap();
            let resp = fixture::done(out);
            assert_eq!(resp.stop, StopReason::MaxTokens);
            assert!(resp.parts.is_empty());
        } else {
            assert!(matches!(dec.finish(), Err(WireError::TruncatedStream(_))));
        }
    }
    let mut dec = make();
    dec.feed(&fixture::event(
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
    ))
    .unwrap();
    assert!(matches!(
        dec.feed(&fixture::event(json!({"type":"message_stop"}))),
        Err(WireError::TruncatedStream(_))
    ));
    assert!(matches!(dec.finish(), Err(WireError::TruncatedStream(_))));
}

#[test]
fn disabled_replacements_are_defined_only_when_offered() {
    let mut req = fixture::request("anthropic");
    for _ in 0..2 {
        req.messages.push(Message {
            role: Role::Assistant,
            parts: vec![ContentPart::Text("ok".into())],
        });
        req.messages.push(req.messages[0].clone());
    }
    let mut tool = ToolSpec {
        name: "lookup".into(),
        description: "original".into(),
        schema: json!({"type":"object"}),
    };
    let hidden = |through| crate::ToolPeriod {
        through,
        disabled: vec!["lookup".into()],
        ..Default::default()
    };
    req.tool_history = Some(vec![
        crate::ToolPeriod {
            previous: vec![tool.clone()],
            ..hidden(1)
        },
        hidden(2),
    ]);
    tool.description = "updated".into();
    req.tools.push(tool);
    req.tools.push(ToolSpec {
        name: "read".into(),
        description: "Read".into(),
        schema: json!({"type":"object"}),
    });
    let body = encode_request(&req).unwrap();
    assert_eq!(body["tools"][0]["description"], "original");
    assert_eq!(body["tools"][0]["defer_loading"], true);
    assert_eq!(body["messages"].as_array().unwrap().len(), 6);
    let offer = &body["messages"][5]["content"][0]["tool"];
    assert_eq!(offer["type"], "tool_definition");
    assert_eq!(offer["definition"]["description"], "updated");
    req.tool_history.as_mut().unwrap()[0]
        .added
        .push("lookup".into());
    assert!(encode_request(&req).is_err());
}

#[test]
fn effort_markers_require_a_supported_model_and_valid_history() {
    let mut req = fixture::request("anthropic");
    req.messages.push(Message {
        role: Role::Assistant,
        parts: vec![ContentPart::Text("answer".into())],
    });
    req.messages.push(req.messages[0].clone());
    req.settings_history = Some(crate::SettingsHistory {
        efforts: vec![(1, Some(Effort::Low))],
        systems: vec![(1, vec!["before".into()])],
    });
    req.model.model.0 = "claude-opus-4-8".into();
    let body = encode_request(&req).unwrap();
    assert_eq!(body["system"][0]["text"], "before");
    assert_eq!(body["output_config"]["effort"], "high");
    assert_eq!(body["messages"].as_array().unwrap().len(), 4);
    assert_eq!(body["messages"][3]["role"], "system");
    for model in ["claude-opus-5", "claude-opus-5-6", "claude-sonnet-5-6"] {
        req.model.model.0 = model.into();
        let body = encode_request(&req).unwrap();
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["messages"][4]["output_config"]["effort"], "high");
    }
    req.effort = Some(Effort::Max);
    let body = encode_request(&req).unwrap();
    assert_eq!(body["messages"][4]["output_config"]["effort"], "max");
    req.settings_history.as_mut().unwrap().efforts[0].0 = 2;
    assert!(encode_request(&req).is_err());
}

#[test]
fn budget_thinking_leaves_room_for_the_answer() {
    let mut req = fixture::request("anthropic");
    for model in [
        "claude-haiku-4-5",
        "claude-sonnet-4-5",
        "claude-3-7-sonnet",
        "claude-opus-4-20250514",
    ] {
        req.model.model.0 = model.into();
        assert_eq!(supported_efforts(model), &Effort::ALL[..4]);
        for (&level, budget) in Effort::ALL.iter().zip([1024, 2048, 8192, 16384, 16384]) {
            req.effort = Some(level);
            req.max_output = 1;
            let out = encode_request(&req).unwrap();
            assert_eq!(
                out["thinking"],
                json!({"type":"enabled","budget_tokens":budget})
            );
            assert_eq!(out["max_tokens"], budget + 1024);
            assert!(out.get("output_config").is_none());
        }
    }
}

#[test]
fn mandatory_thinking_cannot_be_disabled_by_a_dated_or_prefixed_route() {
    let mut req = fixture::request("anthropic");
    req.model.model.0 = "anthropic/claude-opus-5-6-20261201".into();
    req.effort = Some(Effort::Off);
    assert!(encode_request(&req).is_err());
    req.effort = None;
    assert!(encode_request(&req).unwrap().get("thinking").is_none());
}

#[test]
fn encodes_output_effort_when_requested() {
    let mut req = fixture::request("anthropic");
    req.model.model.0 = "claude-opus-4-7".into();
    for (level, expected) in [
        (Effort::Low, "low"),
        (Effort::Medium, "medium"),
        (Effort::High, "high"),
        (Effort::XHigh, "xhigh"),
        (Effort::Max, "max"),
    ] {
        req.effort = Some(level);
        let out = encode_request(&req).unwrap();
        assert_eq!(out["thinking"], json!({"type":"adaptive"}));
        assert_eq!(out["output_config"], json!({"effort": expected}));
    }
    req.effort = None;
    assert!(encode_request(&req).unwrap().get("output_config").is_none());
}

#[test]
fn requires_message_start_and_disallows_blocks_after_stop_reason() {
    let block = start(0, json!({"type":"text","text":""}));
    for ev in [
        block.clone(),
        update(0, json!({"type":"text_delta","text":"x"})),
        close(0),
    ] {
        let mut dec = AnthropicDecoder::default();
        for kind in ["ping", "vendor_extension"] {
            assert!(
                dec.feed(&fixture::event(json!({"type":kind})))
                    .unwrap()
                    .is_empty()
            );
        }
        let err = dec.feed(&fixture::event(ev)).unwrap_err();
        assert!(matches!(err, WireError::Protocol(s) if s.contains("before message_start")));
    }
    let mut dec = AnthropicDecoder::default();
    for ev in [
        json!({"type":"message_start"}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"ping"}),
        json!({"type":"vendor_extension"}),
    ] {
        assert!(dec.feed(&fixture::event(ev)).unwrap().is_empty());
    }
    let err = dec.feed(&fixture::event(block)).unwrap_err();
    assert!(matches!(err, WireError::Protocol(s) if s.contains("after stop reason")));
}

#[test]
fn omitted_tool_input_requires_object_arguments_at_stop() {
    for raw in ["{\"x\":1}", "[]", ""] {
        let mut dec = AnthropicDecoder::default();
        for ev in [
            json!({"type":"message_start"}),
            start(0, json!({"type":"tool_use","id":"a","name":"f"})),
            update(0, json!({"type":"input_json_delta","partial_json":raw})),
        ] {
            dec.feed(&fixture::event(ev)).unwrap();
        }
        let out = dec.feed(&fixture::event(close(0)));
        if raw.starts_with('{') {
            out.unwrap();
            dec.feed(&fixture::event(json!({
                "type":"message_delta","delta":{"stop_reason":"tool_use"}
            })))
            .unwrap();
            let resp = fixture::done(
                dec.feed(&fixture::event(json!({"type":"message_stop"})))
                    .unwrap(),
            );
            assert!(
                matches!(&resp.parts[0], ContentPart::ToolCall { args, .. } if args == &json!({"x":1}))
            );
        } else {
            assert!(matches!(out, Err(WireError::Protocol(_))));
        }
    }
}

#[test]
fn maps_model_context_window_stop_to_context_overflow() {
    let mut dec = AnthropicDecoder::default();
    dec.feed(&fixture::event(json!({"type":"message_start"})))
        .unwrap();
    let out = dec.feed(&fixture::event(json!({
        "type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"}
    })));
    assert!(matches!(out, Err(WireError::ContextOverflow(_))));
}

#[test]
fn truncated_tool_json_distinguishes_max_tokens_from_protocol_error() {
    for reason in ["max_tokens", "tool_use"] {
        let mut dec = AnthropicDecoder::default();
        for ev in [
            json!({"type":"message_start"}),
            start(
                0,
                json!({"type":"tool_use","id":"a","name":"read","input":{}}),
            ),
            update(
                0,
                json!({"type":"input_json_delta","partial_json":"{\"path\":"}),
            ),
            close(0),
            start(1, json!({"type":"text","text":"partial"})),
            close(1),
            start(
                2,
                json!({"type":"tool_use","id":"b","name":"write","input":{}}),
            ),
            close(2),
            json!({"type":"message_delta","delta":{"stop_reason":reason}}),
        ] {
            dec.feed(&fixture::event(ev)).unwrap();
        }
        let out = dec.feed(&fixture::event(json!({"type":"message_stop"})));
        if reason == "max_tokens" {
            let resp = fixture::done(out.unwrap());
            assert_eq!(resp.stop, StopReason::MaxTokens);
            assert_eq!(resp.parts, vec![ContentPart::Text("partial".into())]);
        } else {
            assert!(matches!(out, Err(WireError::Protocol(_))), "{out:?}");
        }
    }
}
