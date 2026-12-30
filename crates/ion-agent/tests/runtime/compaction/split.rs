use super::super::{call, calls, extensions::unit, inline::Masked};
use super::*;
use ion_ai::codec::anthropic::encode_request;
use serde_json::{Value, json};

#[tokio::test]
async fn two_overflow_splits_survive_reopen_then_manual_compaction() {
    active(true).await;
}

#[tokio::test]
async fn two_proactive_splits_precede_agent_checkpoint() {
    active(false).await;
}

async fn active(overflow: bool) {
    let batch = |id, text: &str| {
        vec![Ok(StreamEvent::Done(calls(vec![call(
            id,
            "work",
            json!({"id":id, "text":text}),
        )])))]
    };
    let mut events = vec![
        batch("first", &"first payload ".repeat(1000)),
        batch("middle", &"middle payload ".repeat(1000)),
    ];
    if overflow {
        events.push(vec![Err(WireError::ContextOverflow("fixture".into()))]);
    }
    events.push(batch("latest", "latest"));
    if overflow {
        events.push(vec![Err(WireError::ContextOverflow("fixture".into()))]);
        events.push(vec![Ok(StreamEvent::Done(say("done")))]);
        events.push(vec![Ok(StreamEvent::Done(say("reopened")))]);
    } else {
        events.push(vec![Ok(StreamEvent::Done(calls(vec![call(
            "end",
            "compact",
            json!({"continue_after_compaction":false}),
        )])))]);
    }
    let script = Arc::new(Masked(
        WireFormat::Anthropic,
        ScriptedProvider::from_events(events),
    ));
    let summaries = Arc::new(ScriptedProvider::new([say("checkpoint")]));
    let tool = fn_tool(
        ToolSpec {
            name: "work".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        |args: Value, ctx: ToolContext| async move {
            let id = args["id"].as_str().unwrap();
            if id == "middle" {
                ctx.catalog().unwrap().extend(vec![unit("extra")]).unwrap();
            }
            Ok(ToolOutput {
                model_view: format!("verified {id}"),
                ..Default::default()
            })
        },
    );
    let mut target = model();
    target.model.0 = "claude-opus-5-5".into();
    let rt = Runtime::builder(script.clone(), target)
        .system(vec!["initial".into()])
        .tools(vec![Arc::new(tool), Arc::new(CompactTool)])
        .context(ContextConfig {
            max_input_bytes: if overflow { 100_000 } else { 5000 },
            reply_reserve_bytes: 0,
            keep_recent_turns: 0,
        })
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..Default::default()
        })
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("split.db");
    let s = rt.open_or_create(&path).await.unwrap();
    s.prompt("do not publish").await.unwrap();
    s.close().await.unwrap();
    let mut next = (**rt.profile()).clone();
    next.system = vec!["new rules".into()];
    let s = Runtime::new(next).open_existing(&path).await.unwrap();
    let rows = s.page(Seq(0), 128).await.unwrap();
    let cuts: Vec<_> = rows
        .iter()
        .filter_map(|r| match r.entry {
            Entry::ContextPruned {
                turn, keep_from, ..
            } => Some((turn, keep_from)),
            _ => None,
        })
        .collect();
    assert!(matches!(cuts.as_slice(), [(a, first), (b, second)] if a == b && first < second));
    let results: Vec<_> = rows
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::ToolResult {
                call_id,
                model_view,
                tool,
                ..
            } if tool == "work" => Some((call_id.as_str(), model_view.as_str())),
            _ => None,
        })
        .collect();
    // Proactive cuts can exhaust the output budget. Replay exactly what was committed.
    let [
        ("first", "verified first"),
        ("middle", middle),
        ("latest", latest),
    ] = results[..]
    else {
        panic!("unexpected tool results: {results:?}");
    };
    if overflow {
        assert_eq!((middle, latest), ("verified middle", "verified latest"));
    }
    let reqs = script.1.requests();
    let exchange = |id: &str, text: &str, result: &str| {
        [
            Message {
                role: Role::Assistant,
                parts: vec![call(id, "work", json!({"id":id, "text": text}))],
            },
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id: id.into(),
                    name: "work".into(),
                    text: result.into(),
                    images: vec![],
                    is_error: false,
                }],
            },
        ]
    };
    let mut expected = vec![
        input("do not publish"),
        input("Earlier work this turn:\nTool (Ok) work  verified first"),
    ];
    expected.extend(exchange("middle", &"middle payload ".repeat(1000), middle));
    let first = &reqs[if overflow { 3 } else { 2 }];
    assert_eq!(first.messages, expected);
    if overflow {
        expected.extend(exchange("latest", "latest", latest));
        assert_eq!(reqs[4].messages, expected);
        // Committing the first split must reproduce the retry's tool boundary.
        assert_eq!(reqs[4].tool_history, first.tool_history);
    }
    let mut expected = vec![
        input("do not publish"),
        input(&format!(
            "Earlier work this turn:\nTool (Ok) work  verified first\nTool (Ok) work  {middle}"
        )),
    ];
    expected.extend(exchange("latest", "latest", latest));
    assert_eq!(reqs.last().unwrap().messages, expected);
    if overflow {
        assert_eq!(s.prompt("next").await.unwrap().text, "reopened");
        expected.push(Message {
            role: Role::Assistant,
            parts: say("done").parts,
        });
        expected.push(input("next"));
        let reopened = script.1.requests().pop().unwrap();
        assert_eq!(reopened.messages, expected);
        let body = encode_request(&reopened).unwrap();
        // Only the latest tool call and the final answer precede the new rules.
        assert_eq!(
            reopened.settings_history.as_ref().unwrap().systems,
            [(2, vec!["initial".to_owned()])]
        );
        assert_eq!(body["system"][0]["text"], "initial");
        let update = body["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(update["role"], "system");
        assert!(update["content"].as_array().unwrap().iter().any(|part| {
            part["text"]
                .as_str()
                .is_some_and(|s| s.ends_with("new rules"))
        }));
        assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    }
    s.close().await.unwrap();
    assert_eq!(summaries.requests().len(), 1);
    // The addition follows the retained middle batch, then becomes part of
    // the initial declarations once that batch is summarized too.
    let first = encode_request(first).unwrap();
    assert_eq!(first["messages"][3]["content"][0]["type"], "tool_addition");
    let second = encode_request(reqs.last().unwrap()).unwrap();
    assert!(
        second["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "extra")
    );
}

#[tokio::test]
async fn hint_yields_to_the_reserved_token_budget() {
    let mut first = say("ok");
    let extra = serde_json::to_vec(&[input("check")]).unwrap().len() as u64;
    first.usage = Some(Usage {
        input: 128_000 - 16_384 - (extra * 2).div_ceil(7),
        ..Default::default()
    });
    let script = Arc::new(ScriptedProvider::new([first, say("done")]));
    let s = Runtime::builder(script.clone(), model())
        .context_window(128_000)
        .compaction_hints(true)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    s.prompt("first").await.unwrap();
    s.prompt("check").await.unwrap();
    assert_eq!(script.requests()[1].messages.last(), Some(&input("check")));
    s.close().await.unwrap();
}

#[tokio::test]
async fn failed_dispatch_does_not_suppress_a_retry_hint() {
    let mut first = say("ok");
    first.usage = Some(Usage {
        input: 64_000,
        ..Default::default()
    });
    let script = Arc::new(ScriptedProvider::from_events([
        vec![Ok(StreamEvent::Done(first))],
        vec![Err(WireError::InvalidRequest("fixture".into()))],
        vec![Ok(StreamEvent::Done(say("done")))],
    ]));
    let s = Runtime::builder(script.clone(), model())
        .context_window(128_000)
        .compaction_hints(true)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    for _ in 0..3 {
        s.prompt("check").await.unwrap();
    }
    for req in &script.requests()[1..] {
        assert_eq!(req.messages.last(), Some(&input("[ctx 64k/128k]")));
    }
    s.close().await.unwrap();
}
