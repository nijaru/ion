#[path = "compaction_evidence/search.rs"]
mod search;

use std::{fs, sync::Arc, time::Duration};

use ion_agent::*;
use ion_session::{OperatorCall, project_messages};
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
async fn saved_facts_override_names_and_json_without_rewriting_model_history() {
    use ion_session::{ItemKind, ToolEvidence, Transcript, prepare_compaction_prefix};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("custom.db");
    let args = json!({"path":"decoy", "payload":"x".repeat(3000)});
    let raw = r#"{"text":"not a report","outcome":"ok"}"#;
    let parts = vec![
        call("a", "read", json!({"path":"never-published"})),
        call("b", "edit", args.clone()),
        call("c", "scan", json!({"scope":17})),
        call("d", "subagent", json!({"prompt":"decoy"})),
    ];
    let provider = ScriptedProvider::new([calls(parts.clone()), say("done")]);
    let inert = |name| {
        fn_tool(spec(name), move |_: Value, _| async move {
            Ok(ToolOutput {
                model_view: raw.into(),
                ..Default::default()
            })
        })
    };
    let runtime = Runtime::builder(provider, model())
        .tools(vec![
            Arc::new(inert("read").with_facts(|_| ToolFacts::Change(vec!["requested".into()]))),
            Arc::new(inert("edit").with_facts(|_| ToolFacts::Read {
                paths: vec!["real".into()],
                label: Some("custom target".into()),
            })),
            Arc::new(
                fn_tool(spec("scan"), move |_: Value, _| async move {
                    Ok(ToolOutput {
                        model_view: raw.into(),
                        evidence: ToolEvidence::summary("reviewed".into()),
                        ..Default::default()
                    })
                })
                .with_facts(|_| ToolFacts::Read {
                    paths: vec!["other".into()],
                    label: None,
                }),
            ),
            Arc::new(inert("subagent")),
        ])
        .build()
        .unwrap();
    let s = runtime.open_or_create(&path).await.unwrap();
    s.prompt("inspect").await.unwrap();
    s.close().await.unwrap();
    let records = SqliteHistory::open(&path)
        .unwrap()
        .page(Seq(0), 64)
        .unwrap();
    let mut transcript = Transcript::new();
    for record in &records {
        assert!(transcript.apply(record));
    }
    let tools: Vec<_> = transcript
        .items()
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::Tool {
                tool,
                target,
                preview,
                ..
            } => Some((tool.as_str(), target.as_deref(), preview.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        [
            ("read", Some("requested"), raw),
            ("edit", Some("custom target"), raw),
            ("scan", Some("other"), "reviewed"),
            ("subagent", None, raw)
        ]
    );
    let cfg = ContextConfig {
        keep_recent_turns: 0,
        max_input_bytes: 32768,
        reply_reserve_bytes: 256,
    };
    let plan = prepare_compaction_prefix(&records, &cfg, None).unwrap();
    assert_eq!(plan.files.read, ["other", "real"]);
    assert!(plan.files.modified.is_empty());
    assert_eq!(plan.recent.len(), 1);
    assert_eq!(plan.recent[0].target, "requested");
    assert!(plan.messages_to_summarize.iter().flat_map(|m| &m.parts).any(|part| matches!(part, ContentPart::ToolCall { name, args, .. } if name == "edit" && args["target"] == "custom target")));
    let source = ReplaySource {
        model: model(),
        scope: None,
        api: None,
    };
    let view = project_messages(&records, &source, &cfg);
    assert_eq!(view.messages[1].parts, parts);
    assert!(
        view.messages[2..6]
            .iter()
            .all(|m| matches!(&m.parts[..], [ContentPart::ToolResult {text, ..}] if text == raw))
    );
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::ToolIntent {tool, args: stored, ..} if tool == "edit" && *stored == args)));
}

#[tokio::test]
async fn command_reminders_exclude_private_launches_and_expire_on_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.db");
    let shell = fn_tool(spec("runner"), |_: Value, ctx| async move {
        ctx.start_command(Duration::ZERO, |io| async move {
            let stop = io.stop.clone();
            let _pipes = io.started();
            stop.cancelled().await;
            Ok(ToolOutput::default())
        })
        .await
    })
    .with_facts(|args| ToolFacts::Command(args["command"].as_str().unwrap().into()))
    .with_command_controls();
    let provider = Arc::new(ScriptedProvider::new([
        calls(vec![call(
            "start",
            "runner",
            json!({"command":"set -e\nreader"}),
        )]),
        say("ready"),
        say("summary"),
        say("waiting"),
        say("reopened"),
    ]));
    let rt = Runtime::builder(provider.clone(), model())
        .tools(vec![Arc::new(shell)])
        .build()
        .unwrap();
    let s = rt.open_or_create(&path).await.unwrap();
    s.run_tool(OperatorCall {
        tool: "runner".into(),
        args: json!({"command":PRIVATE}),
        include_in_context: false,
    })
    .await
    .unwrap()
    .wait()
    .await
    .unwrap();
    s.prompt("start").await.unwrap();
    let page = s.page(Seq(0), 64).await.unwrap();
    let ids: Vec<_> = page
        .iter()
        .filter_map(|r| {
            let Entry::ToolResult { model_view, .. } = &r.entry else {
                return None;
            };
            model_view
                .lines()
                .next()?
                .strip_prefix("Running: command_id=")
        })
        .collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    s.prompt("status").await.unwrap();
    let requests = provider.requests();
    let messages = &requests.last().unwrap().messages;
    assert!(!serde_json::to_string(messages).unwrap().contains(ids[0]));
    let note = messages.last().unwrap().text();
    assert!(
        note.contains("Uncollected runner")
            && note.contains(ids[1])
            && note.contains("reader")
            && !note.contains(PRIVATE),
        "{note}"
    );
    s.close().await.unwrap();

    let s = rt.open_or_create(&path).await.unwrap();
    s.prompt("after reopen").await.unwrap();
    let requests = provider.requests();
    let messages = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert!(!messages.contains("Uncollected runner"), "{messages}");
    assert!(!messages.contains(ids[0]));
    s.close().await.unwrap();
}

#[tokio::test]
async fn script_evidence_matches_the_full_journal_without_revealing_private_calls() {
    let script = fn_tool(
        spec("wrapper"),
        |args: Value, ctx: ToolContext| async move {
            ctx.invoke_tool("inner", args).await?;
            ctx.invoke_tool("inner", json!({"path":"opaque"})).await?;
            Ok(ToolOutput::default())
        },
    )
    .with_facts(|_| ToolFacts::Group);
    let check = fn_tool(spec("check"), |_: Value, _| async {
        Err(ToolError::InvalidArgs(RAW.into()))
    })
    .with_facts(|_| ToolFacts::Command(REASON.into()));
    let inner = fn_tool(spec("inner"), |args: Value, ctx: ToolContext| async move {
        let _ = ctx.invoke_tool("check", json!({})).await;
        ctx.invoke_tool(
            "edit",
            json!({
                "destination":args["path"], "body":RAW
            }),
        )
        .await?;
        Ok(ToolOutput::default())
    })
    .with_facts(|args| {
        if args["path"] == "opaque" {
            ToolFacts::Other
        } else {
            ToolFacts::Group
        }
    });
    let edit = fn_tool(spec("edit"), |args: Value, _| async move {
        Ok(ToolOutput {
            evidence: ion_session::ToolEvidence::publication(vec![
                args["destination"].as_str().unwrap().into(),
                "extra".into(),
            ]),
            model_view: RAW.into(),
            ..Default::default()
        })
    })
    .with_facts(|args| {
        ToolFacts::Change(vec![
            args["destination"].as_str().unwrap().into(),
            "extra".into(),
        ])
    });
    let provider = Arc::new(ScriptedProvider::new([
        calls(vec![call("batch", "wrapper", json!({"path":"main"}))]),
        say("finished"),
        say("summary"),
        say("continued"),
        say("summary two"),
        say("reopened"),
    ]));
    let rt = Runtime::builder(provider.clone(), model())
        .tools(vec![
            Arc::new(script),
            Arc::new(inner),
            Arc::new(edit),
            Arc::new(check),
        ])
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested.db");
    let s = rt.open_or_create(&path).await.unwrap();
    s.run_tool(OperatorCall {
        tool: "wrapper".into(),
        args: json!({"path":PRIVATE}),
        include_in_context: false,
    })
    .await
    .unwrap()
    .wait()
    .await
    .unwrap();
    s.prompt("update files").await.unwrap();
    let records = s.page(Seq(0), 64).await.unwrap();
    let cfg = ContextConfig {
        keep_recent_turns: 0,
        max_input_bytes: 32768,
        reply_reserve_bytes: 256,
    };
    let plan = ion_session::prepare_compaction_prefix(&records, &cfg, None).unwrap();
    assert_eq!(plan.files.modified, ["main", "extra"]);
    assert_eq!(plan.recent.len(), 2);
    assert_eq!(plan.recent[0].target, "wrapper");
    assert_eq!(plan.recent[0].status, ToolStatus::Error);
    assert_eq!(plan.recent[1].target, "main");
    assert!(plan.recent.iter().all(|note| note.excerpt.is_empty()));
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    let page = s.page(Seq(0), 64).await.unwrap();
    let Entry::Compaction { files, recent, .. } = &page.last().unwrap().entry else {
        panic!()
    };
    assert_eq!(*files, plan.files);
    assert_eq!(*recent, plan.recent);
    s.prompt("continue").await.unwrap();
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    s.close().await.unwrap();

    let s = rt.open_or_create(&path).await.unwrap();
    let page = s.page(Seq(0), 128).await.unwrap();
    let Entry::Compaction { files, recent, .. } = &page.last().unwrap().entry else {
        panic!()
    };
    assert_eq!(*files, plan.files);
    assert_eq!(*recent, plan.recent);
    s.prompt("check retained evidence").await.unwrap();
    let requests = provider.requests();
    let messages = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert!(messages.contains("main") && messages.contains("extra"));
    for hidden in [PRIVATE, RAW, REASON, "opaque"] {
        assert!(!messages.contains(hidden), "{hidden}");
    }
    s.close().await.unwrap();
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
            evidence: ion_session::ToolEvidence::publication(vec!["source".into()]),
            model_view: EDIT.into(),
            ..Default::default()
        })
    })
    .with_facts(|_| ToolFacts::Change(vec!["source".into()]));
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
            summarizer: Some(ion_agent::ResolvedModel::new(summary.clone(), model())),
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
    s.set_model(task.clone(), other.clone(), None, None, None)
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

const REMOTE: &str = "mcp__remote__send_receipt_with_a_long_descriptive_name";
const DUMP: &str = "operator-only ledger dump";
const TASK: &str = "Summarize the sample without changing the ledger.";
const ROW: &str = "Verify every figure against the ledger.";

/// A tight budget cannot buy room with the user's own words or with an unobserved
/// effect: the trailing task and the whole status survive both cuts, the private
/// operator command stays out of the model's view, and the effect runs once.
#[tokio::test]
async fn a_tight_budget_keeps_the_explicit_task_and_an_unobserved_effect() {
    let dir = tempfile::tempdir().unwrap();
    let receipts = dir.path().join("receipts");
    let send = fn_tool(spec(REMOTE), {
        let receipts = receipts.clone();
        move |_: Value, _: ToolContext| {
            let receipts = receipts.clone();
            async move {
                use std::io::Write;
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(receipts)?
                    .write_all(b"x")?;
                Err(ToolError::Unknown("no reply from service".into()))
            }
        }
    });
    let dump = fn_tool(spec("bash"), |_: Value, _| async {
        Ok(ToolOutput {
            model_view: DUMP.into(),
            ..Default::default()
        })
    });
    let skill = format!(
        "<skill name=\"report\" location=\"/srv/report/SKILL.md\">\nReferences are relative to /srv/report.\n\n{ROW}\n{}\n</skill>\n\n{TASK}",
        "ledger row ".repeat(400)
    );
    assert!(skill.len() > 4096);
    let task = Arc::new(ScriptedProvider::new([
        calls(vec![call("send-1", REMOTE, json!({}))]),
        say("The receipt is unconfirmed."),
        say("Reviewed the ledger."),
        say("No further action."),
    ]));
    let cfg = ContextConfig {
        max_input_bytes: 2600,
        reply_reserve_bytes: 64,
        keep_recent_turns: 0,
    };
    let rt = Runtime::builder(task.clone(), model())
        .cwd(dir.path())
        .context(cfg.clone())
        .tools(vec![Arc::new(send), Arc::new(dump)])
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(
                Arc::new(ScriptedProvider::new([])),
                model(),
            )),
            ..Default::default()
        })
        .build()
        .unwrap();
    let s = rt
        .open_or_create(dir.path().join("journal.db"))
        .await
        .unwrap();
    let h = s.history().unwrap();
    let t = s
        .run_tool(OperatorCall {
            tool: "bash".into(),
            args: json!({"command": DUMP}),
            include_in_context: false,
        })
        .await
        .unwrap()
        .turn();
    s.wait(t).await.unwrap();
    let t = s.submit(input(&skill)).await.unwrap().turn();
    s.wait(t).await.unwrap();
    let sent = task.requests().len();
    assert_eq!(
        s.compact(None).await.unwrap(),
        CompactOutcome::LocalFallback
    );
    let t = s.prompt("Report the ledger status.").await.unwrap().turn;
    s.wait(t).await.unwrap();
    assert_eq!(
        s.compact(None).await.unwrap(),
        CompactOutcome::LocalFallback
    );

    let page = h.page(Seq(0), 256).unwrap();
    let summaries: Vec<&str> = page
        .iter()
        .filter_map(|rec| match &rec.entry {
            Entry::Compaction { summary, .. } => Some(summary.as_str()),
            _ => None,
        })
        .collect();
    let [first, second] = <[&str; 2]>::try_from(summaries.as_slice()).expect("two durable cuts");
    for summary in [first, second] {
        assert!(summary.contains(&format!("User: {TASK}")), "{summary}");
        assert!(!summary.contains(ROW), "{summary}");
        for line in summary.lines().filter(|line| line.starts_with("Tool ")) {
            let status = line
                .strip_prefix("Tool (")
                .and_then(|rest| rest.split_once(')').map(|(head, _)| head));
            assert!(
                matches!(status, Some("Ok") | Some("Error") | Some("Unknown")),
                "clipped status: {line}"
            );
        }
    }
    assert!(first.contains("(Unknown)"), "{first}");
    s.close().await.unwrap();
    let s = rt
        .open_existing(dir.path().join("journal.db"))
        .await
        .unwrap();
    s.prompt("Review only.").await.unwrap();
    assert_eq!(task.requests().len(), sent + 2);
    let limit = cfg.max_input_bytes - cfg.reply_reserve_bytes;
    for req in &task.requests()[sent..] {
        let context = serde_json::to_string(&req.messages).unwrap();
        assert_eq!(
            context.matches("verify before retrying").count(),
            1,
            "{context}"
        );
        assert!(context.contains("send-1"), "{context}");
        let bytes = serde_json::to_vec(req).unwrap().len();
        assert!(bytes <= limit, "{bytes} > {limit}");
    }
    let mut views = vec![serde_json::to_string(&task.requests()).unwrap()];
    views.extend(summaries.iter().map(|s| s.to_string()));
    for view in views {
        assert!(!view.contains(DUMP), "{view}");
        assert!(!view.contains("!!"), "private command leaked: {view}");
    }
    assert_eq!(fs::read(receipts).unwrap(), b"x");
    s.close().await.unwrap();
}
