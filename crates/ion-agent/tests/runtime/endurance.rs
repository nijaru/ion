use std::{
    fs::{self, OpenOptions},
    io::Write,
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use ion_agent::*;
use ion_session::SqliteHistory;
use serde_json::{Value, json};

use super::{call, calls, input, model, say};

const WINDOW: usize = 8;
const BATCH: usize = WINDOW * 2;
const PROCESSES: usize = 3;
const CHILD: &str = "ION_TEST_ENDURANCE_BATCH";
const DB: &str = "session.db";
const SOURCE: &str = "generated.rs";

#[tokio::test]
async fn saved_coding_session() {
    if let Ok(batch) = std::env::var(CHILD) {
        assert_eq!(
            std::env::current_dir().unwrap(),
            fs::canonicalize(std::env::var_os("HOME").unwrap()).unwrap()
        );
        run_batch(batch.parse().unwrap()).await;
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    for batch in 0..PROCESSES {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "endurance::saved_coding_session", "--nocapture"])
            .current_dir(dir.path())
            .env_clear()
            .env("HOME", dir.path())
            .env(CHILD, batch.to_string())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert_eq!(
                    status.code(),
                    Some(if batch + 1 == PROCESSES { 0 } else { 73 })
                );
                break;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("batch {batch} stalled");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let turns = (batch + 1) * BATCH;
        let size = |file: &str| dir.path().join(file).metadata().map_or(0, |m| m.len());
        eprintln!(
            "turns={turns} db_bytes={} wal_bytes={}",
            size(DB),
            size("session.db-wal")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(SOURCE)).unwrap(),
            (1..=turns).map(line).collect::<String>()
        );
        let history = SqliteHistory::open(dir.path().join(DB)).unwrap();
        assert!(history.unfinished_turn().unwrap().is_none());
        let records = history.page(Seq(0), 1024).unwrap();
        let count =
            |predicate: fn(&Entry) -> bool| records.iter().filter(|r| predicate(&r.entry)).count();
        assert_eq!(count(|e| matches!(e, Entry::TurnStarted { .. })), turns);
        assert_eq!(count(|e| matches!(e, Entry::ToolIntent { .. })), turns);
        assert_eq!(
            count(|e| matches!(
                e,
                Entry::ToolResult {
                    status: ToolStatus::Ok,
                    ..
                }
            )),
            turns
        );
        assert_eq!(
            count(|e| matches!(
                e,
                Entry::TurnEnded {
                    outcome: TurnOutcome::Failed(_),
                    ..
                }
            )),
            turns / WINDOW
        );
        assert_eq!(
            count(|e| matches!(e, Entry::Compaction { .. })),
            turns / WINDOW
        );
    }
    dir.close().unwrap();
}

fn line(n: usize) -> String {
    format!("pub const STEP_{n}: usize = {n};\n")
}

fn check_outcome(n: usize, outcome: &TurnOutcome) {
    if n.is_multiple_of(WINDOW) {
        assert!(
            matches!(outcome, TurnOutcome::Failed(reason) if reason.contains("scripted interruption")),
            "{outcome:?}"
        );
    } else {
        assert_eq!(outcome, &TurnOutcome::Completed);
    }
}

async fn run_batch(batch: usize) {
    let start = batch * BATCH;
    let turns = start + 1..=start + BATCH;
    let script = Arc::new(ScriptedProvider::from_events(turns.clone().flat_map(|n| {
        let edit = call(&format!("edit-{n}"), "append", json!({"line": line(n)}));
        // Fail after the mutation, not before dispatch. A retry must not append twice.
        let answer = if n % WINDOW == 0 {
            Err(WireError::Protocol("scripted interruption".into()))
        } else {
            Ok(StreamEvent::Done(say("added")))
        };
        [vec![Ok(StreamEvent::Done(calls(vec![edit])))], vec![answer]]
    })));
    let summaries = Arc::new(ScriptedProvider::new(
        turns
            .clone()
            .filter(|n| n % WINDOW == 0)
            .map(|n| say(&format!("checkpoint-{n}"))),
    ));
    let append = fn_tool(
        ToolSpec {
            name: "append".into(),
            description: "Append Rust source".into(),
            schema: json!({"type":"object","properties":{"line":{"type":"string"}},"required":["line"]}),
        },
        |args: Value, _| async move {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(SOURCE)
                .unwrap();
            let line = args["line"].as_str().unwrap();
            file.write_all(line.as_bytes()).unwrap();
            Ok(ToolOutput {
                model_view: format!("Appended {line}"),
                ..Default::default()
            })
        },
    );
    let rt = Runtime::builder(script.clone(), model())
        .cwd(std::env::current_dir().unwrap())
        .tools(vec![Arc::new(append)])
        .compaction(CompactionPolicy {
            enabled: false,
            keep_recent_tokens: 0,
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..Default::default()
        })
        .build()
        .unwrap();
    let session = if start == 0 {
        rt.open_new(DB).await
    } else {
        rt.open_existing(DB).await
    }
    .unwrap();
    assert!(matches!(
        rt.open_existing(DB).await,
        Err(RuntimeError::Journal(JournalError::LeaseHeld))
    ));
    let submit = |n| {
        session.submit_keyed(
            RequestKey(format!("step-{n}")),
            input(&format!("Add STEP_{n}")),
        )
    };
    for n in 1..=start {
        let replay = submit(n).await.unwrap();
        assert_eq!(replay.turn(), TurnId(n as u64));
        let Admission::Existing {
            status: ReceiptStatus::Settled(outcome),
            ..
        } = replay
        else {
            panic!("lost receipt for step {n}");
        };
        check_outcome(n, &outcome);
    }
    assert!(script.requests().is_empty());
    for n in turns {
        let turn = submit(n).await.unwrap().turn();
        assert_eq!(turn, TurnId(n as u64));
        let result = session.wait_task(turn).await.unwrap();
        check_outcome(n, &result.outcome);
        if n % WINDOW == 0 {
            assert_eq!(
                session.compact(None).await.unwrap(),
                CompactOutcome::Compacted
            );
        }
    }
    let requests = script.requests();
    assert_eq!(requests.len(), BATCH * 2);
    let mut peak = 0;
    for (i, req) in requests.iter().enumerate() {
        // User, call, result, answer per turn plus the latest checkpoint.
        assert!(req.messages.len() <= 4 * WINDOW + 2);
        if i % 2 == 1 {
            let n = start + i / 2 + 1;
            assert!(matches!(req.messages.last().unwrap().parts.as_slice(),
                [ContentPart::ToolResult { call_id, text, is_error: false, .. }]
                    if call_id == &format!("edit-{n}") && text.contains(line(n).trim_end())));
        }
        let bytes = serde_json::to_vec(req).unwrap();
        peak = peak.max(bytes.len());
        let previous = start + (i / (2 * WINDOW)) * WINDOW;
        if previous > 0 && i % (2 * WINDOW) == 0 {
            assert!(
                String::from_utf8(bytes)
                    .unwrap()
                    .contains(&format!("checkpoint-{previous}"))
            );
        }
    }
    let cuts = summaries.requests();
    assert_eq!(cuts.len(), BATCH / WINDOW);
    eprintln!(
        "batch={batch} peak_task_request_bytes={peak} peak_summary_request_bytes={}",
        cuts.iter()
            .map(|r| serde_json::to_vec(r).unwrap().len())
            .max()
            .unwrap()
    );
    if batch + 1 < PROCESSES {
        // Settled effects, but no Session::close or SQLite destructors.
        std::process::exit(73);
    }
    assert!(session.close().await.unwrap().cleanup_errors.is_empty());
    let reopened = rt.open_existing(DB).await.unwrap();
    assert!(reopened.close().await.unwrap().cleanup_errors.is_empty());
}
