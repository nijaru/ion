use std::sync::Arc;

use ion_runtime::*;

use super::{input, model, say};

#[tokio::test]
async fn model_dispatch_compacts_saved_turns_and_keeps_recent_context() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.db");
    let recent = "recent context ".repeat(6);
    let active = "active constraint ".repeat(7);
    let script = Arc::new(ScriptedProvider::new([
        say(&format!("First conclusion. {}", "a".repeat(140))),
        say(&recent),
        say("done"),
    ]));
    let cfg = ContextConfig {
        max_input_bytes: 1024,
        reply_reserve_bytes: 64,
        keep_recent_turns: 1,
    };
    let rt = Runtime::builder(script.clone(), model())
        .context(cfg.clone())
        .build()
        .unwrap();
    let s = rt.open_or_create(&path).await.unwrap();
    let history = s.history().unwrap();
    s.prompt(format!("Original intent. {}", "x".repeat(420)))
        .await
        .unwrap();
    let cut = history.rev().unwrap();
    s.prompt(&recent).await.unwrap();
    s.close().await.unwrap();

    let s = rt.open_existing(&path).await.unwrap();
    assert_eq!(s.prompt(&active).await.unwrap().text, "done");
    let req = script.requests();
    let sizes: Vec<_> = req
        .iter()
        .map(|req| serde_json::to_vec(req).unwrap().len())
        .collect();
    assert!(
        sizes
            .iter()
            .all(|&n| n <= cfg.max_input_bytes - cfg.reply_reserve_bytes),
        "{sizes:?}"
    );
    let [summary, recent_input, recent_answer, active_input] = req[2].messages.as_slice() else {
        panic!("expected summary, recent turn, and active input")
    };
    assert_eq!(*recent_input, input(&recent));
    assert_eq!(recent_answer.parts, [ContentPart::Text(recent)]);
    assert_eq!(*active_input, input(&active));

    let records = history.page(Seq(0), 64).unwrap();
    let [rec] = records
        .iter()
        .filter(|rec| matches!(rec.entry, Entry::Compaction { .. }))
        .collect::<Vec<_>>()[..]
    else {
        panic!("expected one durable compaction")
    };
    let Entry::Compaction {
        covered_through,
        summary: text,
        ..
    } = &rec.entry
    else {
        unreachable!();
    };
    assert_eq!(*covered_through, cut);
    assert!(text.contains("Original intent."));
    assert!(text.contains("First conclusion."));
    assert_eq!(summary.parts, [ContentPart::Text(text.clone())]);
    s.close().await.unwrap();
}

#[tokio::test]
async fn oversized_active_turn_dispatches_without_compacting() {
    let script = Arc::new(ScriptedProvider::new([say("done")]));
    let rt = Runtime::builder(script.clone(), model())
        .context(ContextConfig {
            max_input_bytes: 256,
            reply_reserve_bytes: 32,
            keep_recent_turns: 0,
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let active = "active input ".repeat(100);
    let summary = tokio::time::timeout(std::time::Duration::from_secs(2), s.prompt(&active))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.text, "done");
    let req = script.requests();
    assert_eq!(req.len(), 1);
    assert_eq!(req[0].messages, [input(&active)]);
    assert!(
        !s.page(Seq(0), 32)
            .await
            .unwrap()
            .iter()
            .any(|rec| matches!(rec.entry, Entry::Compaction { .. }))
    );
    s.close().await.unwrap();
}
