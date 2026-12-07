#[path = "compaction_evidence/search.rs"]
mod search;

use std::{fs, sync::Arc, time::Duration};

use ion_core::{OperatorCall, project_messages};
use ion_runtime::*;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::{call, calls, input, model, say};

const STEER: &str = "Keep the compatibility fixture unchanged.";
const DETAIL: &str = "diagnostic E014 on row 37";
const PASS: &str = "test result: ok. 1 passed";
const EDIT: &str = "changed source to revision two";
const PRIVATE: &str = "operator-only receipt";
const RAW: &str = "raw capture only";
const REASON: &str = "private deliberation";

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: String::new(),
        schema: json!({"type":"object"}),
    }
}

fn compare(
    records: &[Record],
    cfg: &ContextConfig,
    route: &ModelRef,
    tail: &str,
    second: bool,
    actual: &[Message],
) {
    let target = ReplaySource {
        model: route.clone(),
        scope: None,
        api: None,
    };
    let uncut: Vec<_> = records
        .iter()
        .filter(|r| !matches!(r.entry, Entry::Compaction { .. }))
        .cloned()
        .collect();
    let view = |rows: &[Record]| {
        let mut messages = project_messages(rows, &target, cfg).messages;
        messages.push(input(tail));
        messages
    };
    let full = view(&uncut);
    let summary = view(records);
    assert_eq!(actual, summary);
    let mut masked = full.clone();
    let mut refs = Vec::new();
    for (i, msg) in masked.iter_mut().enumerate() {
        for part in &mut msg.parts {
            if let ContentPart::ToolResult {
                text,
                is_error: false,
                ..
            } = part
                && text.len() > 256
            {
                refs.push(i);
                *text = format!("[saved output: message {i}]");
            }
        }
    }
    // The last message is the next prompt, not part of the frozen checkpoint.
    let corpus = &full[..full.len() - 1];
    let scan = search::find(corpus, "diagnostic");
    let search::Outcome::Hit {
        message,
        quote,
        is_error: false,
        ..
    } = scan.outcome
    else {
        panic!("diagnostic not located: {:?}", scan.outcome)
    };
    assert!(refs.contains(&message) && quote.contains(DETAIL));
    for query in [PRIVATE, RAW, REASON] {
        assert!(!matches!(
            search::find(corpus, query).outcome,
            search::Outcome::Hit { .. }
        ));
    }
    assert_eq!(
        matches!(
            search::find(corpus, EDIT).outcome,
            search::Outcome::Hit { .. }
        ),
        second
    );
    if second {
        assert!(matches!(search::find(corpus, "no reply").outcome,
            search::Outcome::Hit {quote, is_error:true, fragment:false, ..}
            if quote.contains("outcome unknown") && quote.contains("no reply from service")));
    }
    let views = [&full, &summary, &masked].map(|m| serde_json::to_string(m).unwrap());
    let [all, cut, mask] = &views;
    assert!(all.contains(DETAIL) && !mask.contains(DETAIL));
    assert!(cut.len() < all.len() && mask.len() < all.len());
    for (i, view) in views.iter().enumerate() {
        for marker in [PRIVATE, RAW, REASON] {
            assert!(!view.contains(marker) && !quote.contains(marker));
        }
        assert!(view.contains(STEER));
        assert_eq!(view.contains(EDIT), second);
        if i != 2 {
            let check = view.find(PASS).unwrap();
            if second {
                assert!(check < view.find(EDIT).unwrap());
            }
        }
        if second {
            assert!(
                view.contains("Unknown") || view.contains("outcome unknown"),
                "uncertainty lost: {view}"
            );
        }
    }
    eprintln!(
        "cut {} · eligible {} B · summary {} B (exact diagnostic: {}) · masked {} B + {} B quote ({} B searched)",
        if second { 2 } else { 1 },
        all.len(),
        cut.len(),
        cut.contains(DETAIL),
        mask.len(),
        quote.len(),
        scan.bytes
    );
}

#[tokio::test]
async fn evidence_at_two_cuts_is_historical_scoped_and_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("journal.db");
    let src = dir.path().join("source");
    let receipts = dir.path().join("receipts");
    fs::write(&src, "one").unwrap();
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let check = fn_tool(spec("check"), {
        let (entered, resume) = (entered.clone(), resume.clone());
        move |_: Value, ctx: ToolContext| {
            let (entered, resume) = (entered.clone(), resume.clone());
            async move {
                assert_eq!(fs::read(ctx.cwd.join("source"))?, b"one");
                entered.notify_one();
                resume.notified().await;
                Ok(ToolOutput {
                    model_view: format!(
                        "{PASS}\n{}{DETAIL}\n{}",
                        ".".repeat(320),
                        "x".repeat(1000)
                    ),
                    raw: Some(RAW.as_bytes().into()),
                    ..Default::default()
                })
            }
        }
    });
    let edit = fn_tool(spec("edit"), |_: Value, ctx: ToolContext| async move {
        fs::write(ctx.cwd.join("source"), "two")?;
        Ok(ToolOutput {
            model_view: EDIT.into(),
            ..Default::default()
        })
    });
    let send = fn_tool(spec("send"), |_: Value, ctx: ToolContext| async move {
        use std::io::Write;
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(ctx.cwd.join("receipts"))?
            .write_all(b"x")?;
        Err(ToolError::Unknown("no reply from service".into()))
    });
    let hidden = fn_tool(spec("bash"), |_: Value, _| async {
        Ok(ToolOutput {
            model_view: PRIVATE.into(),
            ..Default::default()
        })
    });
    let mut done = say("Recorded the check.");
    done.parts.push(ContentPart::Reasoning {
        text: REASON.into(),
        sig: None,
        source: None,
    });
    let task = Arc::new(ScriptedProvider::new([
        calls(vec![call("check-1", "check", json!({}))]),
        done,
        calls(vec![call("edit-1", "edit", json!({"path":"source"}))]),
        calls(vec![call("send-1", "send", json!({}))]),
        say("Inspect the receipt before taking further action."),
        say("Reviewed."),
    ]));
    let cfg = ContextConfig {
        max_input_bytes: 32768,
        reply_reserve_bytes: 256,
        keep_recent_turns: 0,
    };
    let summary = Arc::new(ScriptedProvider::new([]));
    let rt = Runtime::builder(task.clone(), model())
        .cwd(dir.path())
        .context(cfg.clone())
        .tools(vec![
            Arc::new(check),
            Arc::new(edit),
            Arc::new(send),
            Arc::new(hidden),
        ])
        .compaction(CompactionPolicy {
            summarizer: Some((summary.clone(), model())),
            ..Default::default()
        })
        .build()
        .unwrap();
    let s = rt.open_or_create(&db).await.unwrap();
    let h = s.history().unwrap();
    let t = s
        .run_tool(OperatorCall {
            tool: "bash".into(),
            args: json!({"command":PRIVATE}),
            include_in_context: false,
        })
        .await
        .unwrap()
        .turn();
    s.wait(t).await.unwrap();
    let t = s
        .submit(input("Check the first revision."))
        .await
        .unwrap()
        .turn();
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    s.steer(t, None, input(STEER)).await.unwrap();
    resume.notify_one();
    s.wait(t).await.unwrap();
    assert_eq!(
        s.compact(None).await.unwrap(),
        CompactOutcome::LocalFallback
    );
    let first = h.page(Seq(0), 256).unwrap();
    assert_eq!(fs::read(&src).unwrap(), b"one");
    let mut other = model();
    other.model.0 = "other".into();
    s.set_model(task.clone(), other.clone(), None, None)
        .await
        .unwrap();
    let edit_prompt = "Change source and send the receipt once.";
    s.prompt(edit_prompt).await.unwrap();
    assert_eq!(fs::read(&src).unwrap(), b"two");
    assert_eq!(
        s.compact(None).await.unwrap(),
        CompactOutcome::LocalFallback
    );
    let second = h.page(Seq(0), 256).unwrap();
    assert!(second.starts_with(&first));
    assert!(second.iter().any(|r| matches!(&r.entry, Entry::ToolResult { tool, status: ToolStatus::Unknown, model_view, .. } if tool == "send" && model_view == "no reply from service")));
    assert!(serde_json::to_string(&second).unwrap().contains(REASON));
    let artifact = second
        .iter()
        .find_map(|r| match &r.entry {
            Entry::ToolResult {
                call_id, artifact, ..
            } if call_id == "check-1" => artifact.as_ref(),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        h.artifact_slice(&artifact.id, 0, 256).unwrap(),
        RAW.as_bytes()
    );
    let rev = h.rev().unwrap();
    s.close().await.unwrap();
    let s = rt.open_existing(&db).await.unwrap();
    assert_eq!(h.rev().unwrap(), rev);
    assert_eq!(task.requests().len(), 5);
    let follow = "Inspect the saved evidence.";
    s.prompt(follow).await.unwrap();
    let after = h.rev().unwrap();
    let reqs = task.requests();
    compare(&first, &cfg, &other, edit_prompt, false, &reqs[2].messages);
    compare(
        &second,
        &cfg,
        &reqs[5].model,
        follow,
        true,
        &reqs[5].messages,
    );
    assert_eq!(reqs[2].model, other);
    let unknown = |msg: &Message| {
        matches!(msg.parts.as_slice(), [ContentPart::ToolResult {call_id, text, is_error: true, ..}]
        if call_id == "send-1" && text.contains("outcome unknown") && text.contains("no reply from service"))
    };
    assert!(reqs[4].messages.iter().any(unknown));
    let summaries = summary.requests();
    assert_eq!(summaries.len(), 2);
    assert!(
        serde_json::to_string(&summaries[1])
            .unwrap()
            .contains("outcome unknown")
    );
    for req in summaries {
        let text = serde_json::to_string(&req).unwrap();
        for marker in [PRIVATE, RAW, REASON] {
            assert!(!text.contains(marker));
        }
    }
    assert_eq!(fs::read(receipts).unwrap(), b"x");
    assert_eq!(h.rev().unwrap(), after);
    s.close().await.unwrap();
}
