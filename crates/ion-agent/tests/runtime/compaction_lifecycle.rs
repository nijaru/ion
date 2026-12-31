use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use std::time::Duration;

use futures_util::stream;
use ion_agent::*;
use ion_session::{OperatorCall, ToolStatus};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::{call, calls, input, model, say};

const GOAL: &str = "Repair parsing without changing the public API.";
const STEER: &str = "Keep the legacy delimiter; do not edit the compatibility fixture.";
const EDIT_ERROR: &str = "original text did not match; file left untouched";

fn diagnostic() -> String {
    format!(
        "parser.rs: patch rejected\n{}\n{EDIT_ERROR}",
        "旧".repeat(900)
    )
}
const PRIVATE_OUTPUT: &str = "local-only operator output";
const PRIVATE_COMMAND: &str = "private-operator-command";
const ACTIVE: &str = "Continue with the next authorized check.";

struct Summarizer {
    first_model: bool,
    requests: Mutex<Vec<Arc<Request>>>,
}

impl ModelProvider for Summarizer {
    fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
        let prompt = summary_prompt(&req);
        self.requests.lock().unwrap().push(req);
        Box::pin(async move {
            if !self.first_model || !prompt["prior_summary"].is_null() {
                return Err(WireError::InvalidRequest(
                    "fixture summarizer failed".into(),
                ));
            }
            // The model double can only quote what the real summarizer request carried.
            let transcript: Vec<Message> =
                serde_json::from_value(prompt["settled_transcript"].clone()).unwrap();
            let text = transcript
                .into_iter()
                .flat_map(|msg| msg.parts)
                .filter_map(|part| match part {
                    ContentPart::ToolResult {
                        text,
                        is_error: true,
                        ..
                    } => Some(text),
                    part => part.text().map(str::to_owned),
                })
                .collect::<Vec<_>>()
                .join("\n");
            Ok(Box::pin(stream::iter([Ok(StreamEvent::Done(say(&text)))])) as EventStream)
        })
    }
}

#[tokio::test]
async fn interrupted_agent_warning_survives_external_and_fallback_summaries() {
    use ion_session::{CommitPlan, Event, Journal, SqliteJournal, TurnMachine};
    for external in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("interrupted.db");
        let task = Arc::new(ScriptedProvider::new([say("verified")]));
        let summaries = Arc::new(ScriptedProvider::new(if external {
            vec![say("No issues.")]
        } else {
            vec![]
        }));
        let rt = Runtime::builder(task.clone(), model())
            .compaction(CompactionPolicy {
                summarizer: Some(ResolvedModel::new(summaries, model())),
                ..Default::default()
            })
            .build()
            .unwrap();
        let mut db = SqliteJournal::open_new(&path, SessionId("peer".into())).unwrap();
        TurnMachine::step(
            &db.head().unwrap(),
            None,
            Event::Submit {
                key: None,
                input: input("update"),
                authority: rt.profile().authority(),
                wall_ms: WallMs(1),
            },
        )
        .unwrap()
        .commit(&mut db)
        .unwrap();
        let turn = TurnId(1);
        let attempt = ion_session::AttemptId(1);
        db.commit(CommitPlan::new(
            &db.head().unwrap(),
            vec![Entry::AgentPrompt {
                turn,
                attempt,
                binding: None,
            }],
        ))
        .unwrap();
        TurnMachine::interrupt_agent(&db.head().unwrap(), turn, attempt, None, WallMs(2))
            .unwrap()
            .commit(&mut db)
            .unwrap();
        drop(db);

        let s = rt.open_existing(&path).await.unwrap();
        let outcome = s.compact(None).await.unwrap();
        assert_eq!(
            outcome,
            if external {
                CompactOutcome::Compacted
            } else {
                CompactOutcome::LocalFallback
            }
        );
        let records = s.page(Seq(0), 64).await.unwrap();
        let Entry::Compaction {
            summary, pinned, ..
        } = &records.last().unwrap().entry
        else {
            unreachable!()
        };
        assert_eq!(summary.contains("Effects unknown"), !external);
        assert!(pinned.iter().any(|p| p.contains("Effects unknown")));
        s.close().await.unwrap();
        let s = rt.open_existing(&path).await.unwrap();
        s.prompt("continue").await.unwrap();
        assert!(
            task.requests()[0]
                .messages
                .iter()
                .any(|m| m.text().contains("Verify state before retrying"))
        );
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn saved_session_repeated_fallback_keeps_earlier_constraints() {
    repeated_cuts(false).await;
}

#[tokio::test]
async fn saved_session_model_then_fallback_keeps_earlier_constraints() {
    repeated_cuts(true).await;
}

#[tokio::test]
async fn rejected_summary_then_model_keeps_original_inputs_after_reopen() {
    let mut mixed = say("unfinished handoff");
    mixed.parts.push(call("unexpected", "write", json!({})));
    let mut truncated = say("partial handoff");
    truncated.stop = StopReason::MaxTokens;
    for rejected in [mixed, truncated, say("")] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cuts.db");
        let task = Arc::new(ScriptedProvider::new([
            say("User: invented"),
            say("checked"),
            say("done"),
        ]));
        let summaries = Arc::new(ScriptedProvider::new([rejected, say("checks complete")]));
        let rt = Runtime::builder(task.clone(), model())
            .compaction(CompactionPolicy {
                summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
                ..Default::default()
            })
            .build()
            .unwrap();
        let s = rt.open_or_create(&db).await.unwrap();
        let constraint = "Do not modify project.toml";
        s.prompt(constraint).await.unwrap();
        assert_eq!(
            s.compact(None).await.unwrap(),
            CompactOutcome::LocalFallback
        );
        s.close().await.unwrap();

        let s = rt.open_existing(&db).await.unwrap();
        s.prompt("Run checks").await.unwrap();
        let fallback = task.requests()[1].messages[0].text();
        assert_eq!(fallback.matches(constraint).count(), 1);
        assert!(!fallback.contains("handoff"));
        assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
        let second = summary_prompt(&summaries.requests()[1]);
        assert_eq!(
            second["prior_summary"],
            fallback
                .strip_prefix("Summary of earlier conversation:\n")
                .unwrap()
        );
        s.close().await.unwrap();

        let s = rt.open_existing(&db).await.unwrap();
        s.prompt("next").await.unwrap();
        let summary = task.requests()[2].messages[0].text();
        assert_eq!(summary.matches(constraint).count(), 1, "{summary}");
        assert_eq!(summary.matches("Run checks").count(), 1);
        assert!(!summary.contains("invented"));
        assert!(
            !s.page(Seq(0), 64)
                .await
                .unwrap()
                .iter()
                .any(|r| matches!(r.entry, Entry::ToolIntent { .. }))
        );
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn recorded_paths_survive_reopen_and_fallback_without_trusting_summary_lists() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("paths.db");
    let path = "src/odd\nname.rs";
    let task = Arc::new(ScriptedProvider::new([
        calls(vec![call(
            "edit",
            "edit",
            json!({"path":path,"additional_files":[{"path":"unpublished.rs"}]}),
        )]),
        say("done"),
        say("reviewed"),
        say("continued"),
    ]));
    let summaries = Arc::new(ScriptedProvider::new([say(
        "## Modified Files\n- invented.rs",
    )]));
    let edit = fn_tool(spec("edit"), move |_: Value, _| async move {
        Ok(ToolOutput {
            evidence: ion_session::ToolEvidence::publication(vec![path.into()]),
            outcome: ion_agent::ToolOutcome::Failure,
            model_view: "Stopped before second publication".into(),
            ..Default::default()
        })
    })
    .with_facts(|args| {
        ToolFacts::Change(vec![
            args["path"].as_str().unwrap().into(),
            "unpublished.rs".into(),
        ])
    });
    let rt = Runtime::builder(task.clone(), model())
        .tools(vec![Arc::new(edit)])
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..Default::default()
        })
        .build()
        .unwrap();
    let s = rt.open_or_create(&db).await.unwrap();
    s.prompt("edit").await.unwrap();
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    s.close().await.unwrap();

    let s = rt.open_existing(&db).await.unwrap();
    s.prompt("review").await.unwrap();
    assert_eq!(
        s.compact(None).await.unwrap(),
        CompactOutcome::LocalFallback
    );
    let second = summary_prompt(&summaries.requests()[1]);
    assert_eq!(second["tracked_modified_files"], json!([path]));
    assert!(
        second["prior_summary"]
            .as_str()
            .unwrap()
            .contains("invented.rs")
    );
    s.close().await.unwrap();

    let s = rt.open_existing(&db).await.unwrap();
    s.prompt("continue").await.unwrap();
    let records = s.page(Seq(0), 64).await.unwrap();
    let cuts: Vec<_> = records
        .iter()
        .filter_map(|r| {
            let Entry::Compaction { files, .. } = &r.entry else {
                return None;
            };
            assert_eq!(files.modified, [path]);
            let text = r.entry.checkpoint_text().unwrap();
            assert!(text.contains(r#"- "src/odd\nname.rs""#));
            Some(checkpoint(&text))
        })
        .collect();
    assert_eq!(cuts.len(), 2);
    let requests = task.requests();
    assert_eq!(requests[2].messages[0], cuts[0]);
    assert_eq!(requests[3].messages[0], cuts[1]);
    s.close().await.unwrap();
}

async fn repeated_cuts(first_model: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.db");
    let req = format!("{GOAL} {}", "Parsing history. ".repeat(14));
    let detail = "New diagnostic context. ".repeat(120);
    let edit = calls(vec![call(
        "failed-edit",
        "edit",
        json!({"path":"parser.rs"}),
    )]);
    let task = Arc::new(ScriptedProvider::from_events([
        vec![Ok(StreamEvent::Done(edit))],
        vec![Ok(StreamEvent::Done(say("No fix applied.")))],
        vec![Ok(StreamEvent::Done(say(&detail)))],
        vec![Err(WireError::ContextOverflow("fixture window".into()))],
        vec![Ok(StreamEvent::Done(say("Retried.")))],
        vec![Ok(StreamEvent::Done(say("After second reopen.")))],
    ]));
    let summary = Arc::new(Summarizer {
        first_model,
        requests: Mutex::default(),
    });
    let edit_started = Arc::new(Notify::new());
    let steer_queued = Arc::new(Notify::new());
    let edit_runs = Arc::new(AtomicUsize::new(0));
    let bash_runs = Arc::new(AtomicUsize::new(0));
    let edit = fn_tool(spec("edit"), {
        let (started, queued, runs) = (
            edit_started.clone(),
            steer_queued.clone(),
            edit_runs.clone(),
        );
        move |_: Value, _| {
            let (started, queued, runs) = (started.clone(), queued.clone(), runs.clone());
            async move {
                runs.fetch_add(1, Relaxed);
                started.notify_one();
                queued.notified().await;
                Ok(ToolOutput {
                    model_view: diagnostic(),
                    outcome: ion_agent::ToolOutcome::Failure,
                    ..Default::default()
                })
            }
        }
    })
    .with_facts(|_| ToolFacts::Change(vec!["parser.rs".into()]));
    let bash = fn_tool(spec("bash"), {
        let runs = bash_runs.clone();
        move |_: Value, _| {
            runs.fetch_add(1, Relaxed);
            async {
                Ok(ToolOutput {
                    model_view: PRIVATE_OUTPUT.into(),
                    raw: Some(PRIVATE_OUTPUT.as_bytes().to_vec()),
                    ..Default::default()
                })
            }
        }
    });
    let hidden = OperatorCall {
        tool: "bash".into(),
        args: json!({"command": PRIVATE_COMMAND}),
        include_in_context: false,
    };
    let mut summary_model = model();
    summary_model.provider = ProviderId("summary".into());
    let rt = Runtime::builder(task.clone(), model())
        .tools(vec![Arc::new(edit), Arc::new(bash)])
        .context(ContextConfig {
            max_input_bytes: 8192,
            reply_reserve_bytes: 64,
            keep_recent_turns: 0,
        })
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(
                summary.clone(),
                summary_model,
            )),
            ..Default::default()
        })
        .build()
        .unwrap();
    let s = rt.open_or_create(&path).await.unwrap();
    let h = s.history().unwrap();
    let op = s.run_tool(hidden.clone()).await.unwrap().turn();
    assert_eq!(s.wait(op).await.unwrap().outcome, TurnOutcome::Completed);
    assert!(task.requests().is_empty());

    let turn = s.submit(input(&req)).await.unwrap().turn();
    tokio::time::timeout(Duration::from_secs(5), edit_started.notified())
        .await
        .unwrap();
    s.steer(turn, None, input(STEER)).await.unwrap();
    steer_queued.notify_one();
    assert_eq!(s.wait(turn).await.unwrap().text, "No fix applied.");
    let end1 = h.rev().unwrap();
    assert_eq!(
        s.compact(None).await.unwrap(),
        if first_model {
            CompactOutcome::Compacted
        } else {
            CompactOutcome::LocalFallback
        }
    );
    let rev1 = h.rev().unwrap();
    let cut1 = h.page(end1, 4).unwrap();
    let text1 = &*cut_text(&cut1, end1);
    assert_eq!(rev1.0, end1.0 + 1);
    for text in [GOAL, STEER, EDIT_ERROR] {
        assert!(text1.contains(text), "first cut omitted {text:?}: {text1}");
    }

    let op = s.run_tool(hidden).await.unwrap().turn();
    assert_eq!(s.wait(op).await.unwrap().outcome, TurnOutcome::Completed);
    assert_eq!(
        s.prompt("Review available checks.").await.unwrap().text,
        detail
    );
    let end2 = h.rev().unwrap();
    assert!(matches!(
        h.page(Seq(end2.0 - 1), 1).unwrap()[0].entry,
        Entry::TurnEnded { .. }
    ));
    let before = h.page(Seq(0), 128).unwrap();
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    assert_eq!(h.rev().unwrap(), end2);
    assert_eq!(task.requests().len(), 3);
    assert_eq!(summary.requests.lock().unwrap().len(), 1);
    assert_eq!((edit_runs.load(Relaxed), bash_runs.load(Relaxed)), (1, 2));

    let retried = s.prompt(ACTIVE).await.unwrap();
    assert_eq!(retried.text, "Retried.");
    let history = h.page(Seq(0), 128).unwrap();
    assert!(history.starts_with(&before));
    let cut2: Vec<_> = h
        .page(end2, 32)
        .unwrap()
        .into_iter()
        .filter(|r| matches!(r.entry, Entry::Compaction { .. }))
        .collect();
    let text2 = &*cut_text(&cut2, end2);
    let rev2 = h.rev().unwrap();
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    assert_eq!(h.rev().unwrap(), rev2);
    assert_eq!(task.requests().len(), 5);
    assert_eq!(
        s.prompt("One more check.").await.unwrap().text,
        "After second reopen."
    );
    s.close().await.unwrap();
    assert_eq!((edit_runs.load(Relaxed), bash_runs.load(Relaxed)), (1, 2));

    let summaries = summary.requests.lock().unwrap();
    let [first, second] = summaries.as_slice() else {
        panic!("expected two summarizer requests")
    };
    let first = summary_prompt(first);
    let second = summary_prompt(second);
    assert!(first["prior_summary"].is_null());
    assert_eq!(second["prior_summary"], text1);
    assert_eq!(first["tracked_modified_files"], json!([]));
    assert_eq!(second["tracked_modified_files"], json!([]));
    let first_transcript: Vec<Message> =
        serde_json::from_value(first["settled_transcript"].clone()).unwrap();
    assert_eq!(first_transcript.first(), Some(&input(&req)));
    assert!(first_transcript.contains(&input(STEER)));
    assert!(first_transcript.iter().flat_map(|m| &m.parts).any(|part| matches!(part,
        ContentPart::ToolResult { name, text, is_error: true, .. } if name == "edit" && text.starts_with("parser.rs: patch rejected") && text.ends_with(EDIT_ERROR) && text.len() < diagnostic().len()
    )));
    assert_eq!(
        second["settled_transcript"],
        json!([
            input("Review available checks."),
            Message {
                role: Role::Assistant,
                parts: vec![ContentPart::Text(detail.clone())]
            }
        ])
    );
    let task = task.requests();
    assert_eq!(task[2].messages[0], checkpoint(text1));
    assert_eq!(task[3].messages.last(), Some(&input(ACTIVE)));
    assert_eq!(task[4].messages, [checkpoint(text2), input(ACTIVE)]);
    assert_eq!(task[5].messages[0], checkpoint(text2));
    assert!(
        serde_json::to_vec(&task[4]).unwrap().len() < serde_json::to_vec(&task[3]).unwrap().len()
    );
    for text in [text1, text2] {
        assert!(
            !text.contains("Modified Files"),
            "failed edit became a write: {text}"
        );
    }
    for marker in [PRIVATE_COMMAND, PRIVATE_OUTPUT] {
        assert!(!serde_json::to_string(&*summaries).unwrap().contains(marker));
        assert!(!serde_json::to_string(&task).unwrap().contains(marker));
        assert!(!text1.contains(marker) && !text2.contains(marker));
    }
    let archived = history
        .iter()
        .filter_map(|rec| match &rec.entry {
            Entry::ToolResult {
                tool,
                status: ToolStatus::Ok,
                artifact: Some(raw),
                ..
            } if tool == "bash" => Some(raw),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(archived.len(), 2);
    for raw in archived {
        assert_eq!(
            h.artifact_slice(&raw.id, 0, 1024).unwrap(),
            PRIVATE_OUTPUT.as_bytes()
        );
    }
    assert!(history.iter().any(
        |rec| matches!(&rec.entry, Entry::SteerAdmitted { input: msg, .. } if *msg == input(STEER))
    ));
    assert!(history.iter().any(|rec| matches!(&rec.entry, Entry::ToolResult { tool, status: ToolStatus::Error, model_view, .. } if tool == "edit" && *model_view == diagnostic())));
    for text in [GOAL, STEER, EDIT_ERROR] {
        assert!(text2.contains(text), "second cut omitted {text:?}: {text2}");
    }
}

fn checkpoint(text: &str) -> Message {
    input(&format!("Summary of earlier conversation:\n{text}"))
}

fn cut_text(records: &[Record], end: Seq) -> String {
    let [
        Record {
            entry:
                Entry::Compaction {
                    covered_through,
                    pinned,
                    ..
                },
            ..
        },
    ] = records
    else {
        panic!("expected exactly one committed cut, got {records:?}");
    };
    assert_eq!(*covered_through, end);
    assert!(pinned.is_empty());
    records[0].entry.checkpoint_text().unwrap()
}

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: String::new(),
        schema: json!({"type":"object"}),
    }
}

fn summary_prompt(req: &Request) -> Value {
    assert!(req.tools.is_empty());
    let [msg] = req.messages.as_slice() else {
        panic!("expected one summarization message")
    };
    assert_eq!(msg.role, Role::User);
    let [ContentPart::Text(text)] = msg.parts.as_slice() else {
        panic!("expected a text transcript")
    };
    serde_json::from_str(text).unwrap()
}
