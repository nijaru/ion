use std::collections::HashSet;

use serde_json::{Value, json};

use super::{anthropic, chat, gemini, responses, tests::request};
use crate::{
    ContentPart, Continuation, Effort, ImageData, Message, OpaqueSig, ReplaySource, Request, Role,
    WireFormat, prefix_hash,
};

fn msg(role: Role, parts: Vec<ContentPart>) -> Message {
    Message { role, parts }
}

fn call(id: &str) -> ContentPart {
    ContentPart::ToolCall {
        id: id.into(),
        name: "run".into(),
        args: json!({}),
        replay: None,
    }
}

fn result(id: &str, text: &str, images: Vec<ImageData>) -> ContentPart {
    ContentPart::ToolResult {
        call_id: id.into(),
        name: "run".into(),
        text: text.into(),
        images,
        is_error: false,
    }
}

fn png() -> ImageData {
    ImageData {
        media_type: "image/png".into(),
        data_b64: "AA==".into(),
    }
}

fn encode(req: &Request) -> [Value; 4] {
    [
        anthropic::encode_request(req).unwrap(),
        chat::encode_request(req, "max_tokens").unwrap(),
        gemini::encode_request(req).unwrap(),
        responses::encode_request(req).unwrap(),
    ]
}

#[test]
fn tool_errors_are_distinct_even_without_diagnostics() {
    let wire = |text: &str, is_error: bool, images| {
        let mut req = request("test");
        req.system.clear();
        let mut output = result("call_a", text, images);
        if let ContentPart::ToolResult { is_error: flag, .. } = &mut output {
            *flag = is_error;
        }
        req.messages = vec![
            msg(Role::Assistant, vec![call("call_a")]),
            msg(Role::Tool, vec![output]),
        ];
        encode(&req)
    };
    for text in ["same output", ""] {
        let success = wire(text, false, vec![]);
        let failure = wire(text, true, vec![]);
        for (ok, err) in success.iter().zip(&failure) {
            assert_ne!(ok, err);
        }
        assert_eq!(success[0]["messages"][1]["content"][0]["is_error"], false);
        assert_eq!(failure[0]["messages"][1]["content"][0]["is_error"], true);
        let response =
            |body: &Value| body["contents"][1]["parts"][0]["functionResponse"]["response"].clone();
        assert_eq!(response(&success[2]), json!({"output":text}));
        assert_eq!(response(&failure[2]), json!({"error":text}));
        assert_eq!(
            success[1]["messages"][1]["content"],
            if text.is_empty() { "(no output)" } else { text }
        );
        assert_eq!(success[3]["input"][1]["output"], text);
        let marked = format!("[Tool error]\n{text}");
        assert_eq!(failure[1]["messages"][1]["content"], marked.trim_end());
        assert_eq!(failure[3]["input"][1]["output"], marked.trim_end());
    }
    let media = wire("", true, vec![png()]);
    assert_eq!(media[1]["messages"][1]["content"], "[Tool error]");
    assert_eq!(media[3]["input"][1]["output"][0]["text"], "[Tool error]");
    assert_eq!(media[3]["input"][1]["output"][1]["type"], "input_image");
    for out in wire(
        "Tool outcome unknown; verify before retrying.",
        true,
        vec![],
    ) {
        assert!(
            out.to_string()
                .contains("Tool outcome unknown; verify before retrying.")
        );
    }
}

#[test]
fn normalizes_links_without_displacing_valid_ids() {
    let long = "call_".to_owned() + &"x".repeat(100);
    let ids = [
        "call_a_b",
        "call_valid",
        "call_a b",
        "call_a\tb",
        &long,
        "🦀",
        "",
    ];
    let mut req = request("test");
    req.system.clear();
    req.messages = vec![
        msg(Role::Assistant, ids.iter().map(|id| call(id)).collect()),
        msg(
            Role::Tool,
            ids.iter().map(|id| result(id, "", vec![])).collect(),
        ),
    ];
    let val = encode(&req);
    assert_eq!(val, encode(&req));
    for (wire, out) in val.iter().enumerate() {
        let mut seen = HashSet::new();
        for (i, id) in ids.iter().enumerate() {
            let (a, b) = match wire {
                0 => (
                    &out["messages"][0]["content"][i]["id"],
                    &out["messages"][1]["content"][i]["tool_use_id"],
                ),
                1 => (
                    &out["messages"][0]["tool_calls"][i]["id"],
                    &out["messages"][i + 1]["tool_call_id"],
                ),
                2 => (
                    &out["contents"][0]["parts"][i]["functionCall"]["id"],
                    &out["contents"][1]["parts"][i]["functionResponse"]["id"],
                ),
                3 => (
                    &out["input"][i]["call_id"],
                    &out["input"][ids.len() + i]["call_id"],
                ),
                _ => unreachable!(),
            };
            assert_eq!(a, b);
            let got = a
                .as_str()
                .unwrap_or_else(|| panic!("missing ID for adapter {wire}: {id:?}"));
            assert!(seen.insert(got));
            assert!(!got.is_empty());
            assert!(got.len() <= if wire == 1 { 40 } else { 64 });
            assert!(!got.chars().any(|c| c.is_control() || c.is_whitespace()));
            if wire != 3 {
                assert!(
                    got.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                );
            }
            if i <= 1 {
                assert_eq!(got, *id);
            }
        }
    }
}

#[test]
fn repeated_call_ids_are_distinct_across_replies_and_stay_paired() {
    let mut req = request("test");
    req.system.clear();
    req.model.model.0 = "gemini-3-flash-preview".into();
    let id = "ion-gemini-local-0";
    req.messages = vec![
        msg(Role::Assistant, vec![call(id)]),
        msg(Role::Tool, vec![result(id, "first", vec![])]),
        msg(Role::Assistant, vec![call(id)]),
        msg(Role::Tool, vec![result(id, "second", vec![])]),
    ];
    let bodies = encode(&req);
    assert_eq!(bodies, encode(&req));
    for (wire, body) in bodies.iter().enumerate() {
        let pair = |i: usize| match wire {
            0 => (
                &body["messages"][i]["content"][0]["id"],
                &body["messages"][i + 1]["content"][0]["tool_use_id"],
            ),
            1 => (
                &body["messages"][i]["tool_calls"][0]["id"],
                &body["messages"][i + 1]["tool_call_id"],
            ),
            2 => (
                &body["contents"][i]["parts"][0]["functionCall"]["id"],
                &body["contents"][i + 1]["parts"][0]["functionResponse"]["id"],
            ),
            _ => (
                &body["input"][i]["call_id"],
                &body["input"][i + 1]["call_id"],
            ),
        };
        let (first, a) = pair(0);
        let (second, b) = pair(2);
        assert_eq!(first, id);
        assert_eq!(first, a);
        assert!(second.as_str().is_some_and(|s| !s.is_empty()));
        assert_ne!(first, second, "{body}");
        assert_eq!(second, b);
    }
}

#[test]
fn anthropic_caches_recent_user_blocks_and_merges_steering() {
    let mut req = request("anthropic");
    req.system = vec!["first".into(), "last".into(), "".into()];
    req.messages.extend([
        msg(Role::Assistant, vec![ContentPart::Text("one".into())]),
        msg(Role::User, vec![ContentPart::Text("next".into())]),
        msg(
            Role::Assistant,
            vec![
                ContentPart::Reasoning {
                    text: "plan".into(),
                    sig: None,
                    source: None,
                },
                call("a"),
                call("b"),
            ],
        ),
        msg(Role::Tool, vec![result("a", "", vec![png()])]),
        msg(Role::Tool, vec![result("b", "", vec![])]),
        msg(
            Role::User,
            vec![
                ContentPart::Text("steer".into()),
                ContentPart::Text("".into()),
            ],
        ),
    ]);
    req.model.model.0 = "claude-sonnet-4-5".into();
    let out = anthropic::encode_request(&req).unwrap();
    let msgs = out["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 5);
    assert!(out["system"][0].get("cache_control").is_none());
    assert_eq!(out["system"][1]["cache_control"]["type"], "ephemeral");
    assert!(msgs[0]["content"][0].get("cache_control").is_none());
    assert_eq!(msgs[2]["content"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(msgs[3]["content"][0]["type"], "tool_use");
    assert!(!out.to_string().contains("plan"));
    assert_eq!(msgs[4]["role"], "user");
    assert_eq!(msgs[4]["content"].as_array().unwrap().len(), 3);
    assert_eq!(msgs[4]["content"][0]["content"][0]["type"], "image");
    assert_eq!(msgs[4]["content"][1]["content"][0]["text"], "(no output)");
    assert_eq!(msgs[4]["content"][2]["text"], "steer");
    assert_eq!(msgs[4]["content"][2]["cache_control"]["type"], "ephemeral");
    assert!(out.get("output_config").is_none());
    assert_eq!(out["thinking"]["type"], "enabled");
}

#[test]
fn anthropic_moves_error_images_after_the_batch_but_before_steering() {
    let mut req = request("anthropic");
    let mut failed = result("a", "failed", vec![png()]);
    if let ContentPart::ToolResult { is_error, .. } = &mut failed {
        *is_error = true;
    }
    req.messages.extend([
        msg(Role::Assistant, vec![call("a"), call("b")]),
        msg(Role::Tool, vec![failed]),
        msg(Role::Tool, vec![result("b", "ok", vec![png()])]),
    ]);
    for steer in [false, true] {
        if steer {
            req.messages
                .push(msg(Role::User, vec![ContentPart::Text("next".into())]));
        }
        let out = anthropic::encode_request(&req).unwrap();
        let content = out["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_array()
            .unwrap();
        assert_eq!(content.len(), if steer { 5 } else { 4 });
        assert_eq!(content[0]["tool_use_id"], "a");
        assert_eq!(content[0]["is_error"], true);
        assert_eq!(content[0]["content"][0]["text"], "failed");
        assert!(
            content[0]["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["type"] == "text")
        );
        assert_eq!(content[1]["tool_use_id"], "b");
        assert_eq!(content[1]["content"][1]["type"], "image");
        assert_eq!(content[2]["text"], "Images from failed tool call a:");
        assert_eq!(content[3]["source"]["data"], png().data_b64);
        if steer {
            assert_eq!(content[4]["text"], "next");
        }
    }
}

#[test]
fn responses_requests_reasoning_conditionally_and_shapes_tool_output() {
    let mut req = request("openai");
    req.effort = None;
    req.model.model.0 = "gpt-4.1".into();
    assert!(
        responses::encode_request(&req)
            .unwrap()
            .get("include")
            .is_none()
    );
    for model in [
        "o1",
        "o3-mini",
        "o4-mini",
        "gpt-5.1",
        "gpt-6-preview",
        "custom/codex",
    ] {
        req.model.model.0 = model.into();
        assert_eq!(
            responses::encode_request(&req).unwrap()["include"],
            json!(["reasoning.encrypted_content"])
        );
    }
    req.model.model.0 = "gpt-4.1".into();
    req.messages = vec![
        msg(
            Role::Assistant,
            vec![
                ContentPart::Reasoning {
                    text: "plain".into(),
                    sig: None,
                    source: None,
                },
                ContentPart::Reasoning {
                    text: "signed".into(),
                    sig: Some(OpaqueSig {
                        provider: req.model.provider.clone(),
                        payload: json!({"type":"reasoning","encrypted_content":"opaque"}),
                    }),
                    source: Some(ReplaySource {
                        scope: None,
                        model: req.model.clone(),
                        api: Some(WireFormat::Responses),
                    }),
                },
                call("call_a"),
                call("call_b"),
            ],
        ),
        msg(
            Role::Tool,
            vec![
                result("call_a", "ok", vec![]),
                result("call_b", "see", vec![png()]),
            ],
        ),
    ];
    let out = responses::encode_request(&req).unwrap();
    assert_eq!(out["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(out["input"][0]["encrypted_content"], "opaque");
    assert_eq!(out["input"][3]["output"], "ok");
    assert_eq!(out["input"][4]["output"][0]["text"], "see");
    assert_eq!(out["input"][4]["output"][1]["type"], "input_image");
    req.model.provider.0 = "foreign".into();
    assert!(
        responses::encode_request(&req)
            .unwrap()
            .get("include")
            .is_none()
    );
    req.effort = Some(Effort::High);
    let out = responses::encode_request(&req).unwrap();
    assert_eq!(out["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(out["reasoning"], json!({"effort":"high","summary":"auto"}));
}

#[test]
fn legacy_reasoning_is_never_promoted_to_visible_text_by_a_codec() {
    let mut req = request("gateway");
    let old: ContentPart = serde_json::from_value(json!({"Reasoning": {
        "text":"private legacy thought", "sig":{"provider":"gateway","payload":"legacy sig"}
    }}))
    .unwrap();
    req.messages.extend([
        msg(
            Role::Assistant,
            vec![
                old,
                ContentPart::Text("public answer".into()),
                call("short"),
            ],
        ),
        msg(Role::Tool, vec![result("short", "tool reply", vec![])]),
    ]);
    for val in encode(&req) {
        let body = val.to_string();
        assert!(
            !body.contains("private legacy thought") && !body.contains("legacy sig"),
            "{body}"
        );
        for public in ["public answer", "tool reply", "short"] {
            assert!(body.contains(public), "{body}");
        }
    }
}
#[test]
fn responses_replays_full_input_if_retained_ids_would_change() {
    let mut req = request("openai");
    req.messages
        .push(msg(Role::Assistant, vec![call("call_bad id")]));
    req.store_responses = true;
    req.continuation = Some(Continuation {
        scope: None,
        response_id: "retained".into(),
        prefix_hash: prefix_hash(&req),
        prefix_len: req.messages.len(),
    });
    req.messages
        .push(msg(Role::Tool, vec![result("call_bad id", "ok", vec![])]));
    let out = responses::encode_request(&req).unwrap();
    assert!(out.get("previous_response_id").is_none());
    assert_eq!(out["input"][1]["call_id"], "call_bad_id");
    assert_eq!(out["input"][1]["call_id"], out["input"][2]["call_id"]);
}

#[test]
fn chat_drops_unknown_foreign_and_standalone_reasoning() {
    let mut req = request("llama.cpp");
    let plan = ContentPart::Reasoning {
        text: "plan".into(),
        sig: None,
        source: Some(ReplaySource {
            scope: None,
            model: req.model.clone(),
            api: Some(WireFormat::ChatCompletions),
        }),
    };
    req.messages = vec![
        msg(
            Role::Assistant,
            vec![plan.clone(), ContentPart::Text("".into())],
        ),
        msg(
            Role::Assistant,
            vec![
                ContentPart::Reasoning {
                    text: "unsigned".into(),
                    sig: None,
                    source: None,
                },
                ContentPart::Text("answer".into()),
                plan,
                call("short"),
            ],
        ),
        msg(Role::Tool, vec![result("short", "", vec![])]),
    ];
    let out = chat::encode_request(&req, "max_tokens").unwrap();
    assert_eq!(out["messages"][1]["content"], "answer");
    assert_eq!(out["messages"][1]["reasoning_content"], "plan");
    assert_eq!(out["messages"][2]["content"], "(no output)");
    for (provider, model) in [("llama.cpp", "other-model"), ("foreign", "model")] {
        req.model.provider.0 = provider.into();
        req.model.model.0 = model.into();
        let out = chat::encode_request(&req, "max_tokens").unwrap();
        assert_eq!(out["messages"][1]["content"], "answer");
        assert_eq!(out["messages"][1]["tool_calls"][0]["id"], "short");
        assert_eq!(out["messages"][2]["tool_call_id"], "short");
        assert!(!out.to_string().contains("plan"));
    }
}
#[test]
fn gemini_links_calls_by_destination_model() {
    let mut req = request("gemini");
    let id = "ion-gemini-local-0";
    req.messages = vec![
        msg(Role::Assistant, vec![call(id), call("foreign")]),
        msg(
            Role::Tool,
            vec![result(id, "ok", vec![]), result("foreign", "ok", vec![])],
        ),
    ];
    for (model, linked) in [
        ("vendor-gemini-2.5-flash", false),
        ("gemini-3-pro-preview", true),
        ("models/gemini-flash-latest", true),
        ("gemini-flash-lite-latest", true),
        ("gemini-pro-latest", true),
        ("gemini-robotics-er-2-preview", true),
        ("gemini-helium", true),
        ("vendor-Gemini-live-4-flash", true),
    ] {
        req.model.model.0 = model.into();
        let out = gemini::encode_request(&req).unwrap();
        for (i, id) in [id, "foreign"].iter().enumerate() {
            let want = linked.then(|| json!(id));
            assert_eq!(
                out["contents"][0]["parts"][i]["functionCall"].get("id"),
                want.as_ref(),
                "{model}"
            );
            assert_eq!(
                out["contents"][1]["parts"][i]["functionResponse"].get("id"),
                want.as_ref(),
                "{model}"
            );
        }
    }
}

#[test]
fn gemini_25_uses_budgets_and_sends_images_after_parallel_results() {
    let mut req = request("gemini");
    req.model.model.0 = "models/gemini-2.5-pro".into();
    req.messages = vec![
        msg(
            Role::Assistant,
            vec![
                ContentPart::Reasoning {
                    text: "plain".into(),
                    sig: None,
                    source: Some(ReplaySource {
                        scope: None,
                        model: req.model.clone(),
                        api: Some(WireFormat::Gemini),
                    }),
                },
                call("a"),
                call("b"),
            ],
        ),
        msg(Role::Tool, vec![result("a", "", vec![png()])]),
        msg(
            Role::Tool,
            vec![result(
                "b",
                "ok",
                vec![ImageData {
                    data_b64: "AQ==".into(),
                    ..png()
                }],
            )],
        ),
    ];
    for (level, budget) in [
        (Effort::Low, 2048),
        (Effort::Medium, 8192),
        (Effort::High, 32768),
        (Effort::XHigh, 32768),
    ] {
        req.effort = Some(level);
        let out = gemini::encode_request(&req).unwrap();
        assert_eq!(
            out["generationConfig"]["thinkingConfig"],
            json!({"thinkingBudget":budget,"includeThoughts":true})
        );
        assert_eq!(
            out["contents"][0]["parts"][0],
            json!({"thought":true,"text":"plain"})
        );
        for i in 0..2 {
            assert!(
                out["contents"][0]["parts"][i + 1]["functionCall"]
                    .get("id")
                    .is_none()
            );
            assert!(
                out["contents"][1]["parts"][i]["functionResponse"]
                    .get("id")
                    .is_none()
            );
        }
        assert_eq!(
            out["contents"][1]["parts"][0]["functionResponse"]["response"]["output"],
            "(see attached image)"
        );
        assert!(
            out["contents"][1]["parts"][0]["functionResponse"]
                .get("parts")
                .is_none()
        );
        assert_eq!(out["contents"][2]["role"], "user");
        assert_eq!(
            out["contents"][2]["parts"][0]["text"],
            "Images from tool result 1:"
        );
        assert_eq!(out["contents"][2]["parts"][1]["inlineData"]["data"], "AA==");
        assert_eq!(
            out["contents"][2]["parts"][2]["text"],
            "Images from tool result 2:"
        );
        assert_eq!(out["contents"][2]["parts"][3]["inlineData"]["data"], "AQ==");
    }
    req.model.model.0 = "gemini-3-pro-preview".into();
    let out = gemini::encode_request(&req).unwrap();
    assert_eq!(
        out["generationConfig"]["thinkingConfig"],
        json!({"thinkingLevel":"HIGH","includeThoughts":true})
    );
    assert_eq!(out["contents"].as_array().unwrap().len(), 2);
    assert_eq!(
        out["contents"][1]["parts"][0]["functionResponse"]["parts"][0]["inlineData"]["mimeType"],
        "image/png"
    );
}

#[test]
fn preserves_tool_call_argument_key_order_for_prefix_caches() {
    let raw = r#"{"path":"src/lib.rs","edits":[{"old_text":"before","new_text":"after"}]}"#;
    let args: serde_json::Value = serde_json::from_str(raw).unwrap();
    let mut req = request("desktop");
    req.messages = vec![msg(
        Role::Assistant,
        vec![ContentPart::ToolCall {
            id: "call_1".into(),
            name: "edit".into(),
            args,
            replay: None,
        }],
    )];
    let out = chat::encode_request(&req, "max_completion_tokens").unwrap();
    let assistant = out["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert_eq!(assistant["tool_calls"][0]["function"]["arguments"], raw);
}
