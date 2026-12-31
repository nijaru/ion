use std::sync::Arc;

use ion_agent::*;

use super::{input, model, say};

#[path = "compaction/signed.rs"]
mod signed;
#[path = "compaction/split.rs"]
mod split;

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
        max_input_bytes: 1064,
        reply_reserve_bytes: 64,
        keep_recent_turns: 1,
    };
    let rt = Runtime::builder(script.clone(), model())
        .context(cfg.clone())
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(
                Arc::new(ScriptedProvider::default()),
                model(),
            )),
            ..CompactionPolicy::default()
        })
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
    assert!(
        req.iter()
            .all(|req| req.session_id.as_ref() == Some(&s.id().0))
    );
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
    // The first prompt is longer than the room this summary has, so it is named
    // as omitted rather than shortened into a different order.
    assert!(text.contains("[instruction omitted"), "{text}");
    assert!(!text.contains(&"x".repeat(20)), "{text}");
    assert!(text.contains("First conclusion."), "{text}");
    assert_eq!(
        summary,
        &input(&format!("Summary of earlier conversation:\n{text}"))
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn automatic_cut_yields_recent_turn_preferences_to_the_actual_window() {
    // One large reply must not be immune to compaction just because it is recent.
    let mut first = say(&"old log ".repeat(600));
    first.usage = None;
    let script = Arc::new(ScriptedProvider::new([first, say("done")]));
    let summaries = Arc::new(ScriptedProvider::new([say("The build failed.")]));
    let rt = Runtime::builder(script.clone(), model())
        .compaction(CompactionPolicy {
            context_window: Some(1000),
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..CompactionPolicy::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("build").await.unwrap();
    s.prompt("fix it without changing dependencies")
        .await
        .unwrap();
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(summaries.requests().len(), 1);
    let next = &requests[1];
    assert_eq!(
        next.messages.last(),
        Some(&input("fix it without changing dependencies"))
    );
    assert!(
        serde_json::to_string(next)
            .unwrap()
            .contains("The build failed.")
    );
    assert!(serde_json::to_vec(next).unwrap().len() <= 750 * 7 / 2);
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

#[tokio::test]
async fn usage_belongs_to_the_measured_context_across_reopen_and_fork() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("usage.db");
    let fork = dir.path().join("fork.db");
    let mut unmeasured = say("second");
    unmeasured.usage = None;
    let script = Arc::new(ScriptedProvider::new([
        say("first"),
        unmeasured,
        say("third"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .context_window(100_000)
        .build()
        .unwrap();
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("start").await.unwrap();
    assert_eq!(s.settings().await.unwrap().context_tokens, Some(4));
    let mut profile = (**rt.profile()).clone();
    profile.system = vec!["instructions ".repeat(1000)];
    let rt = Runtime::new(profile);
    s.reload_profile(rt.profile().clone()).await.unwrap();
    assert!(s.settings().await.unwrap().context_tokens.unwrap() > 3000);
    s.prompt("next").await.unwrap();
    let n = s.settings().await.unwrap().context_tokens.unwrap();
    assert!(n > 3000);
    let h = s.history().unwrap();
    let source = h.head().unwrap().model_context.unwrap().source.clone();
    let usage = ion_session::estimate_context_tokens(
        &h.page(Seq(0), 32).unwrap(),
        &source,
        &rt.profile().context,
        0,
        Seq(0),
    );
    assert!(!usage.from_usage);
    let cut = h.fork_cut(h.rev().unwrap()).unwrap();
    s.close().await.unwrap();
    ion_session::SqliteJournal::fork_journal(
        &path,
        &fork,
        SessionId(uuid::Uuid::now_v7().to_string()),
        &cut,
    )
    .unwrap();
    for db in [&fork, &path] {
        let s = rt.open_existing(db).await.unwrap();
        assert_eq!(s.settings().await.unwrap().context_tokens, Some(n));
        if db == &path {
            s.prompt("last").await.unwrap();
            assert_eq!(s.settings().await.unwrap().context_tokens, Some(4));
        }
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn automatic_summary_must_leave_room_for_the_retained_request() {
    let mut first = say("first answer");
    first.usage = Some(Usage {
        input: 900,
        ..Usage::default()
    });
    let script = Arc::new(ScriptedProvider::new([first, say("done")]));
    let summary = "x".repeat(2300);
    let summaries = Arc::new(ScriptedProvider::new([say(&summary)]));
    let rt = Runtime::builder(script.clone(), model())
        .context(ContextConfig {
            max_input_bytes: 32_000,
            reply_reserve_bytes: 100,
            keep_recent_turns: 0,
        })
        .compaction(CompactionPolicy {
            context_window: Some(1000),
            keep_recent_tokens: 0,
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..CompactionPolicy::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("original constraint").await.unwrap();
    let active = "active ".repeat(100);
    s.prompt(&active).await.unwrap();
    assert_eq!(summaries.requests().len(), 1);
    let req = &script.requests()[1];
    assert_eq!(req.messages.last(), Some(&input(&active)));
    let bytes = serde_json::to_vec(req).unwrap().len();
    assert!((bytes * 2).div_ceil(7) <= 750, "{bytes}");
    assert!(s.page(Seq(0), 32).await.unwrap().iter().any(|r| matches!(
        &r.entry, Entry::Compaction { summary, .. } if summary.contains("original constraint")
    )));
    s.close().await.unwrap();
}

#[tokio::test]
async fn measured_history_above_the_byte_fallback_stays_in_the_model_window() {
    let history = "x".repeat(500_000);
    let mut first = say(&history);
    first.usage = Some(Usage {
        input: 74_168,
        output: 555,
        ..Usage::default()
    });
    let script = Arc::new(ScriptedProvider::new([first, say("done")]));
    let summaries = Arc::new(ScriptedProvider::new([say("unexpected summary")]));
    let rt = Runtime::builder(script.clone(), model())
        .compaction(CompactionPolicy {
            context_window: Some(272_000),
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..CompactionPolicy::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("start").await.unwrap();
    assert_eq!(s.prompt("continue").await.unwrap().text, "done");
    assert!(summaries.requests().is_empty());
    assert_eq!(script.requests()[1].messages[1].parts, say(&history).parts);
    s.close().await.unwrap();
}

#[tokio::test]
async fn completed_answer_over_window_is_kept_and_compacted_before_next_prompt() {
    let mut answer = say("original answer");
    answer.usage = Some(Usage {
        input: 100_001,
        output: 3,
        ..Default::default()
    });
    let script = Arc::new(ScriptedProvider::new([answer, say("next answer")]));
    let summaries = Arc::new(ScriptedProvider::new([say("first turn")]));
    let s = Runtime::builder(script.clone(), model())
        .compaction(CompactionPolicy {
            context_window: Some(100_000),
            keep_recent_tokens: 0,
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..Default::default()
        })
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let first = s.prompt("first").await.unwrap();
    assert_eq!(first.text, "original answer");
    assert_eq!(first.outcome, TurnOutcome::Completed);
    assert_eq!(script.requests().len(), 1);
    assert_eq!(s.prompt("next").await.unwrap().text, "next answer");
    assert_eq!(script.requests().len(), 2);
    let requests = summaries.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].messages[0].text().contains("original answer"));
    s.close().await.unwrap();
}

#[tokio::test]
async fn reported_token_threshold_uses_the_summary_model_and_preserves_the_active_request() {
    let mut first = say("verified output");
    first.usage = Some(Usage {
        input: 90_000,
        ..Usage::default()
    });
    let script = Arc::new(ScriptedProvider::new([first, say("done")]));
    let summarizer = Arc::new(ScriptedProvider::new([say(
        "## Goal\nRetain exact constraints.",
    )]));
    let mut summary_model = model();
    summary_model.model = ModelId("summary".into());
    let rt = Runtime::builder(script.clone(), model())
        .context(ContextConfig {
            max_input_bytes: 32_000,
            reply_reserve_bytes: 100,
            keep_recent_turns: 0,
        })
        .compaction(CompactionPolicy {
            keep_recent_tokens: 0,
            summarizer: Some(ion_agent::ResolvedModel::new(
                summarizer.clone(),
                summary_model.clone(),
            )),
            ..CompactionPolicy::default()
        })
        .context_window(100_000)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("Do not change public names.").await.unwrap();
    assert_eq!(s.prompt("active").await.unwrap().text, "done");
    let calls = summarizer.requests();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].model, summary_model);
    assert_eq!(calls[0].session_id.as_ref(), Some(&s.id().0));
    assert!(calls[0].tools.is_empty());
    assert_eq!(calls[0].max_output, 4096);
    let prompt = serde_json::to_string(&calls[0].messages).unwrap();
    assert!(prompt.contains("Do not change public names."));
    assert!(prompt.contains("verified output"));
    assert!(!prompt.contains("\"active\""));
    let reqs = script.requests();
    assert_eq!(reqs[1].messages.last(), Some(&input("active")));
    assert!(
        matches!(&reqs[1].messages[0].parts[..], [ContentPart::Text(text)] if text.contains("Retain exact constraints."))
    );
    assert_eq!(reqs[1].max_output, 16_384);
    s.close().await.unwrap();
}

#[tokio::test]
async fn summary_route_keeps_its_window_effort_and_output_across_provider_refresh() {
    let primary = ScriptedProvider::new([say("small"), say(&"log ".repeat(10_000))]);
    let summary = Arc::new(ScriptedProvider::new([say("checkpoint")]));
    let mut route = ResolvedModel::new(Arc::new(ScriptedProvider::default()), model());
    route.model.model = ModelId("summary".into());
    route.context_window = Some(8192);
    route.effort = Some(Effort::Low);
    route.max_output = Some(1024);
    let id = route.model.clone();
    let rt = Runtime::builder(primary, model())
        .effort(Effort::High)
        .compaction(CompactionPolicy {
            context_window: Some(262_144),
            summarizer: Some(route),
            ..Default::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.refresh_providers(None, Some((summary.clone(), id.clone())))
        .await
        .unwrap();
    s.prompt("first").await.unwrap();
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    s.prompt("second").await.unwrap();
    assert_eq!(
        s.compact(None).await.unwrap(),
        CompactOutcome::LocalFallback
    );
    let calls = summary.requests();
    assert_eq!(
        calls.len(),
        1,
        "an oversized transcript must not be dispatched"
    );
    assert_eq!(calls[0].model, id);
    assert_eq!(calls[0].effort, Some(Effort::Low));
    assert_eq!(calls[0].max_output, 1024);
    s.close().await.unwrap();
}

#[tokio::test]
async fn compact_tool_waits_for_settlement_and_continues_once() {
    use super::{call, calls};
    use serde_json::json;
    let args = json!({"instructions": "Keep the exact API.", "continue_after_compaction": true});
    let script = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("schedule", "compact", args.clone()),
            call("duplicate", "compact", args.clone()),
        ]),
        calls(vec![call("recursive", "compact", args)]),
        say("finished work"),
    ]));
    let summarizer = Arc::new(ScriptedProvider::new([say(
        "## Next Steps\nVerify the API.",
    )]));
    let rt = Runtime::builder(script.clone(), model())
        .compaction(CompactionPolicy {
            enabled: false,
            summarizer: Some(ion_agent::ResolvedModel::new(summarizer.clone(), model())),
            ..CompactionPolicy::default()
        })
        .tools(vec![Arc::new(CompactTool)])
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let s = rt
        .open_or_create(dir.path().join("manual.db"))
        .await
        .unwrap();
    let history = s.history().unwrap();
    let mut observer = s.observe();
    let turn = s
        .submit(input("Verify the public API."))
        .await
        .unwrap()
        .turn();
    let out = s.wait(turn).await.unwrap();
    assert!(out.text.is_empty());
    let final_turn = s.wait_task(turn).await.unwrap();
    assert_eq!(final_turn.text, "finished work");
    assert!(final_turn.rev > out.rev);
    s.close().await.unwrap();

    let mut settlements = Vec::new();
    while let Some(notice) = observer.recv().await {
        if let Notice::TurnSettled {
            turn,
            rev,
            continuation,
            ..
        } = notice
        {
            settlements.push((turn, rev, continuation));
        }
    }
    assert_eq!(
        settlements,
        [
            (turn, out.rev, Some(final_turn.turn)),
            (final_turn.turn, final_turn.rev, None),
        ]
    );

    let req = script.requests();
    assert_eq!(req.len(), 3);
    assert!(req[0].tools.iter().any(|tool| tool.name == "compact"));
    let continuation = serde_json::to_string(&req[1].messages).unwrap();
    assert!(continuation.contains("next concrete unfinished step"));
    assert!(continuation.contains("Verify the API."));
    let summary = summarizer.requests();
    assert_eq!(summary.len(), 1);
    let transcript = serde_json::to_string(&summary[0].messages).unwrap();
    for phrase in [
        "Keep the exact API.",
        "remaining authorized work",
        "Verify the public API.",
    ] {
        assert!(transcript.contains(phrase));
    }

    let records = history.page(Seq(0), 128).unwrap();
    let mut view = ion_session::Transcript::new();
    for record in &records {
        assert!(view.apply(record));
    }
    let inputs: Vec<_> = records
        .iter()
        .filter_map(|rec| match &rec.entry {
            Entry::TurnStarted { origin, input, .. } => Some((*origin, input)),
            _ => None,
        })
        .collect();
    let [
        (ion_session::PromptOrigin::User(_), original),
        (ion_session::PromptOrigin::Continuation, generated),
    ] = inputs.as_slice()
    else {
        panic!("incorrect turn attribution: {inputs:?}")
    };
    assert_eq!(req[1].messages.last(), Some(*generated));
    assert!(
        view.items()
            .iter()
            .any(|i| matches!(&i.kind, ion_session::ItemKind::User(m) if m == *original))
    );
    assert!(
        !view
            .items()
            .iter()
            .any(|i| matches!(&i.kind, ion_session::ItemKind::User(m) if m == *generated))
    );
    assert!(view.items().iter().any(
        |i| matches!(&i.kind, ion_session::ItemKind::Notice(s) if s.contains("continuation"))
    ));
    let ended = records
        .iter()
        .find(|r| matches!(r.entry, Entry::TurnEnded { turn, .. } if turn == out.turn))
        .unwrap()
        .seq;
    let compacted = records
        .iter()
        .find(|r| matches!(r.entry, Entry::Compaction { .. }))
        .unwrap();
    assert!(compacted.seq > ended);
    assert!(
        matches!(compacted.entry, Entry::Compaction { covered_through, .. } if covered_through == ended)
    );
    let statuses = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::ToolResult { tool, status, .. } if tool == "compact" => Some(*status),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        statuses,
        [ToolStatus::Ok, ToolStatus::Error, ToolStatus::Error]
    );
}

#[tokio::test]
async fn recovering_a_continuation_does_not_reenable_recursive_compaction() {
    use ion_session::{CommitPlan, Journal, SqliteJournal};
    let script = Arc::new(ScriptedProvider::new([
        super::calls(vec![super::call(
            "nested",
            "compact",
            serde_json::json!({"continue_after_compaction": true}),
        )]),
        say("done"),
    ]));
    let runtime = |provider: Arc<ScriptedProvider>| {
        Runtime::builder(provider, model())
            .tools(vec![Arc::new(CompactTool)])
            .compaction(CompactionPolicy {
                enabled: false,
                summarizer: Some(ion_agent::ResolvedModel::new(
                    Arc::new(ScriptedProvider::new([say("summary")])),
                    model(),
                )),
                ..CompactionPolicy::default()
            })
            .build()
            .unwrap()
    };
    let rt = runtime(script.clone());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("continuation.db");
    // Replay a real checkpoint through its summary, before the continuation's
    // first model call. Recovery must follow the admission, not the summary.
    let seed = runtime(Arc::new(ScriptedProvider::new([
        super::calls(vec![super::call(
            "schedule",
            "compact",
            serde_json::json!({"continue_after_compaction": true}),
        )]),
        say("finished"),
    ])));
    let source = dir.path().join("seed.db");
    let first = seed.open_new(&source).await.unwrap();
    let turn = first.submit(input("start")).await.unwrap().turn();
    let end = first.wait(turn).await.unwrap();
    first.wait_task(turn).await.unwrap();
    let id = first.id().clone();
    first.close().await.unwrap();
    // Observer pages redact model context and cannot be replayed.
    let records = SqliteJournal::open_existing(source)
        .unwrap()
        .all_records()
        .unwrap();
    let cut = records
        .iter()
        .position(|r| matches!(r.entry, Entry::Compaction { .. }))
        .unwrap();
    let mut db = SqliteJournal::open_new(&path, id).unwrap();
    db.commit(CommitPlan {
        session: db.head().unwrap().session,
        expected_rev: Seq(0),
        entries: records.into_iter().take(cut + 1).map(|r| r.entry).collect(),
    })
    .unwrap();
    drop(db);
    let s = rt.open_existing(&path).await.unwrap();
    let a = s.history().unwrap().unfinished_turn().unwrap().unwrap();
    assert_eq!(a.prompt, Some(PromptOrigin::Continuation));
    assert_eq!(s.wait(end.turn).await.unwrap(), end);
    assert!(
        matches!(s.wait_task(end.turn).await, Err(RuntimeError::PassiveTurn(t)) if t == a.turn)
    );
    assert!(script.requests().is_empty());
    s.resume(
        ExecutionId {
            session_id: s.id().clone(),
            turn: a.turn,
            generation: a.generation,
        },
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(s.wait_task(end.turn).await.unwrap().text, "done");
    let records = s.page(Seq(0), 32).await.unwrap();
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::ToolResult { tool, status: ToolStatus::Error, .. } if tool == "compact")));
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::Compaction { .. }))
            .count(),
        1
    );
    s.close().await.unwrap();
    let reopened = rt.open_existing(&path).await.unwrap();
    assert_eq!(reopened.wait_task(end.turn).await.unwrap().text, "done");
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn accepted_steering_supersedes_the_compact_tools_finish_decision() {
    use super::{call, calls};
    use serde_json::{Value, json};
    use tokio::sync::Notify;

    for compact_first in [false, true] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let gate = fn_tool(
            ToolSpec {
                name: "gate".into(),
                description: String::new(),
                schema: json!({"type":"object"}),
            },
            {
                let (started, release) = (started.clone(), release.clone());
                move |_: Value, _| {
                    let (started, release) = (started.clone(), release.clone());
                    async move {
                        started.notify_one();
                        release.notified().await;
                        Ok(ToolOutput::default())
                    }
                }
            },
        );
        let mut batch = vec![
            call("g", "gate", json!({})),
            call(
                "c",
                "compact",
                json!({"continue_after_compaction":compact_first}),
            ),
        ];
        if compact_first {
            batch.reverse();
        }
        let task = Arc::new(ScriptedProvider::new([
            calls(batch),
            say("handled steering"),
        ]));
        let summaries = Arc::new(ScriptedProvider::new([say("checkpoint")]));
        let rt = Runtime::builder(task.clone(), model())
            .tools(vec![Arc::new(gate), Arc::new(CompactTool)])
            .compaction(CompactionPolicy {
                summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
                ..Default::default()
            })
            .build()
            .unwrap();
        let s = rt.open_memory().await.unwrap();
        let turn = s.submit(input("start")).await.unwrap().turn();
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        let steer = input("Check the result before finishing.");
        assert_eq!(
            s.steer(turn, Some(RequestKey("steer".into())), steer.clone())
                .await
                .unwrap(),
            Admission::Steered(turn)
        );
        release.notify_one();
        assert_eq!(s.wait(turn).await.unwrap().text, "handled steering");
        s.close().await.unwrap();
        let req = task.requests();
        assert_eq!(req.len(), 2);
        assert_eq!(req[1].messages.iter().filter(|m| **m == steer).count(), 1);
        assert_eq!(summaries.requests().len(), 1);
    }
}

#[tokio::test]
async fn compact_tool_can_finish_without_a_continuation() {
    use futures_util::stream;
    use std::time::Duration;
    use tokio::{sync::oneshot, time::timeout};
    let (entered, ready) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let schedule = super::calls(vec![super::call(
        "schedule",
        "compact",
        serde_json::json!({"continue_after_compaction": false}),
    )]);
    let summary: EventStream = Box::pin(stream::once(async {
        entered.send(()).unwrap();
        gate.await.unwrap();
        Ok(StreamEvent::Done(say("## Progress\nVerified completion.")))
    }));
    let script = Arc::new(ScriptedProvider::from_streams([
        Ok(Box::pin(stream::iter([Ok(StreamEvent::Done(schedule))])) as EventStream),
        Ok(summary),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(CompactTool)])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    timeout(Duration::from_secs(5), async {
        let turn = s.submit(input("finish")).await.unwrap().turn();
        ready.await.unwrap();
        let end = s.wait(turn).await.unwrap();
        assert!(end.text.is_empty());
        let join = s.wait_task(turn);
        tokio::pin!(join);
        // Queue a status request after the wait subscription as an actor barrier.
        tokio::select! {
            biased;
            out = &mut join => panic!("joined during summary: {out:?}"),
            status = s.status_detail() => assert!(status.unwrap().compacting),
        }
        release.send(()).unwrap();
        assert_eq!(join.await.unwrap(), end);
        assert!(!s.status_detail().await.unwrap().compacting);
    })
    .await
    .unwrap();
    s.close().await.unwrap();
    let req = script.requests();
    assert_eq!(req.len(), 2);
    assert!(req[1].tools.is_empty());
}

#[tokio::test]
async fn usage_hints_are_ephemeral_and_throttled() {
    let script = Arc::new(ScriptedProvider::new(
        [64_000, 66_000, 72_000, 65_000, 1].map(|n| {
            let mut resp = say("ok");
            resp.usage = Some(Usage {
                input: n,
                ..Usage::default()
            });
            resp
        }),
    ));
    let rt = Runtime::builder(script.clone(), model())
        .context_window(128_000)
        .compaction_hints(true)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    for _ in 0..5 {
        s.prompt("check").await.unwrap();
    }
    let hints: Vec<_> = script
        .requests()
        .into_iter()
        .map(|req| match &req.messages.last().unwrap().parts[..] {
            [ContentPart::Text(s)] if s.starts_with("[ctx ") => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        hints,
        [
            None,
            Some("[ctx 64k/128k]".into()),
            None,
            Some("[ctx 72k/128k]".into()),
            Some("[ctx 65k/128k]".into())
        ]
    );
    assert!(
        !serde_json::to_string(&s.page(Seq(0), 128).await.unwrap())
            .unwrap()
            .contains("[ctx ")
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn manual_compaction_commits_a_cut_without_admitting_a_turn() {
    let script = Arc::new(ScriptedProvider::new([
        say("first answer"),
        say("condensed"),
    ]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    assert_eq!(
        s.compact(None).await.unwrap(),
        CompactOutcome::NothingToCompact
    );
    s.prompt("first request").await.unwrap();
    assert_eq!(
        s.compact(Some("preserve the file names".into()))
            .await
            .unwrap(),
        CompactOutcome::Compacted
    );
    assert_eq!(
        s.compact(None).await.unwrap(),
        CompactOutcome::NothingToCompact
    );
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    let [ContentPart::Text(prompt)] = requests[1].messages[0].parts.as_slice() else {
        panic!("expected a text compaction prompt");
    };
    let summary: serde_json::Value = serde_json::from_str(prompt).unwrap();
    assert_eq!(summary["custom_instructions"], "preserve the file names");
    let log = s.page(Seq(0), 32).await.unwrap();
    assert_eq!(
        log.iter()
            .filter(|r| matches!(r.entry, Entry::TurnStarted { .. }))
            .count(),
        1
    );
    assert!(log.iter().any(
        |r| matches!(&r.entry, Entry::Compaction { summary, .. } if summary.contains("condensed"))
    ));
    s.close().await.unwrap();
}

#[tokio::test]
async fn refreshing_credentials_validates_both_routes_before_replacing_either() {
    let active = Arc::new(ScriptedProvider::new([say("old")]));
    let summary = Arc::new(ScriptedProvider::new([say("summary")]));
    let rt = Runtime::builder(active.clone(), model())
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(summary.clone(), model())),
            ..Default::default()
        })
        .build()
        .unwrap();
    let session = rt.open_memory().await.unwrap();
    let new = Arc::new(ScriptedProvider::new([say("new")]));
    let mut stale = model();
    stale.model.0.push_str("-stale");
    assert!(matches!(
        session
            .refresh_providers(Some((new.clone(), model())), Some((new.clone(), stale)))
            .await,
        Err(RuntimeError::InvalidConfig(_))
    ));
    session.prompt("first").await.unwrap();
    assert_eq!(active.requests().len(), 1);
    assert!(new.requests().is_empty());
    session
        .refresh_providers(Some((new.clone(), model())), Some((summary, model())))
        .await
        .unwrap();
    session.prompt("second").await.unwrap();
    assert_eq!(new.requests().len(), 1);
    session.close().await.unwrap();
}

#[tokio::test]
async fn in_flight_manual_compaction_cancels_before_cut_and_allows_route_replacement() {
    #[derive(Default)]
    struct Block(tokio::sync::Notify);
    impl ModelProvider for Block {
        fn stream(&self, _: Arc<Request>) -> StreamFuture<'_> {
            self.0.notify_one();
            Box::pin(std::future::pending())
        }
    }
    let old = Arc::new(Block::default());
    let rt = Runtime::builder(ScriptedProvider::new([say("answer")]), model())
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(old.clone(), model())),
            ..Default::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("preserve this").await.unwrap();
    let rev = s.status().await.unwrap().0;
    let job = s.start_compact(None).await.unwrap();
    old.0.notified().await;
    let new = Arc::new(ScriptedProvider::new([say("replacement summary")]));
    assert!(matches!(
        s.refresh_providers(None, Some((new.clone(), model())))
            .await,
        Err(RuntimeError::Compacting)
    ));
    job.cancel();
    let (first, second) = tokio::join!(job.wait(), job.wait());
    assert_eq!(first.unwrap(), CompactOutcome::Cancelled);
    assert_eq!(second.unwrap(), CompactOutcome::Cancelled);
    assert_eq!(job.wait().await.unwrap(), CompactOutcome::Cancelled);
    assert_eq!(s.status().await.unwrap().0, rev);
    assert!(new.requests().is_empty());
    s.refresh_providers(None, Some((new.clone(), model())))
        .await
        .unwrap();
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    assert_eq!(new.requests().len(), 1);
    s.close().await.unwrap();
}

#[tokio::test]
async fn manual_compaction_returns_the_summarizer_error_when_local_fallback_cannot_fit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.db");
    let rt = Runtime::builder(ScriptedProvider::new([say("settled")]), model())
        .build()
        .unwrap();
    let s = rt.open_or_create(&path).await.unwrap();
    s.prompt("work").await.unwrap();
    let rev = s.status().await.unwrap().0;
    s.close().await.unwrap();

    let rt = Runtime::builder(ScriptedProvider::new([say("")]), model())
        .context(ContextConfig {
            max_input_bytes: 65,
            reply_reserve_bytes: 64,
            keep_recent_turns: 0,
        })
        .build()
        .unwrap();
    let s = rt.open_existing(path).await.unwrap();
    assert_eq!(
        s.compact(None).await.unwrap_err().to_string(),
        "protocol error: summarizer returned no text"
    );
    let st = s.status_detail().await.unwrap();
    assert_eq!(st.rev, rev);
    assert!(!st.compacting);
    s.close().await.unwrap();
}
