use super::super::{call, calls};
use super::*;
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
            json!({"text":text}),
        )])))]
    };
    let mut events = vec![
        batch("first", &"old payload ".repeat(1000)),
        batch("middle", &"middle payload ".repeat(1000)),
    ];
    if overflow {
        events.push(vec![Err(WireError::ContextOverflow("fixture".into()))]);
    }
    events.push(batch("latest", "new"));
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
    let script = Arc::new(ScriptedProvider::from_events(events));
    let summaries = Arc::new(ScriptedProvider::new([say("checkpoint")]));
    let tool = fn_tool(
        ToolSpec {
            name: "work".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        |_: Value, _| async {
            Ok(ToolOutput {
                model_view: "verified".into(),
                ..Default::default()
            })
        },
    );
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool), Arc::new(CompactTool)])
        .context(ContextConfig {
            max_input_bytes: if overflow { 100_000 } else { 5000 },
            reply_reserve_bytes: 0,
            keep_recent_turns: 0,
        })
        .compaction(CompactionPolicy {
            summarizer: Some((summaries.clone(), model())),
            ..Default::default()
        })
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("split.db");
    let s = rt.open_or_create(&path).await.unwrap();
    s.prompt("do not publish").await.unwrap();
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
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
    assert_eq!(
        rows.iter()
            .filter(|r| matches!(&r.entry,Entry::ToolResult {tool,..} if tool=="work"))
            .count(),
        3
    );
    let reqs = script.requests();
    let split = &reqs.last().unwrap().messages;
    assert_eq!(split[0], input("do not publish"));
    let text = serde_json::to_string(split).unwrap();
    assert!(text.contains("verified") && text.contains("latest") && !text.contains("old payload"));
    assert!(!text.contains("middle payload"));
    if overflow {
        assert_eq!(s.prompt("next").await.unwrap().text, "reopened");
        assert!(
            script
                .requests()
                .last()
                .unwrap()
                .messages
                .starts_with(split)
        );
        assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    }
    s.close().await.unwrap();
    assert_eq!(summaries.requests().len(), 1);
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
