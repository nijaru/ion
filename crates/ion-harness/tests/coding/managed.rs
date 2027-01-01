use super::*;
use ion_agent::{Notice, Session};
use ion_harness::BashTool;
use ion_session::OperatorCall;
use serde_json::Value;
use std::sync::Arc;
use tokio::time::timeout;

fn runtime(root: &Path) -> Runtime {
    Runtime::builder(ScriptedProvider::new([say("unused")]), model())
        .tools(vec![Arc::new(BashTool::new(root.into()))])
        .build()
        .unwrap()
}

fn shell(args: Value) -> OperatorCall {
    OperatorCall {
        tool: "bash".into(),
        args,
        include_in_context: true,
    }
}

async fn execute(s: &Session, args: Value) -> (ToolStatus, String) {
    timeout(Duration::from_secs(6), async {
        let mut obs = s.observe();
        s.run_tool(shell(args)).await.unwrap().wait().await.unwrap();
        loop {
            if let Notice::Committed(rec) = obs.recv().await.unwrap()
                && let Entry::ToolResult {
                    status, model_view, ..
                } = rec.entry
            {
                return (status, model_view);
            }
        }
    })
    .await
    .unwrap()
}

async fn start(s: &Session, command: &str) -> String {
    let (status, view) = execute(s, json!({"command":command, "yield_ms":0})).await;
    assert_eq!(status, ToolStatus::Yielded, "{view}");
    view.lines()
        .next()
        .unwrap()
        .strip_prefix("Running: command_id=")
        .unwrap()
        .into()
}

#[tokio::test]
async fn collecting_a_yielded_failure_preserves_the_diagnostic_log() {
    let dir = tempdir().unwrap();
    let s = runtime(dir.path()).open_memory().await.unwrap();
    let id = start(&s, "read line; echo prefix; echo 'error[E0308]: mismatch'; for i in {1..200}; do echo cleanup; done; exit 7").await;
    let (status, view) = execute(&s, json!({"command_id":id,"stdin":"ok\n","yield_ms":3000})).await;
    assert_eq!(status, ToolStatus::Error);
    let path = super::bash::spill(&view).unwrap();
    let log = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    // This session exposes only Bash. Give log coordinates, not a call to
    // a tool that is absent (and may change again on reopen).
    assert!(!view.contains("[read "), "{view}");
    assert!(view.contains("[Log lines: offset=2 limit=12]"), "{view}");
    assert_eq!(
        log,
        format!(
            "prefix\nerror[E0308]: mismatch\n{}",
            "cleanup\n".repeat(200)
        )
    );
    assert!(s.commands().is_empty());
    s.close().await.unwrap();
}

#[tokio::test]
async fn oversized_waits_do_not_reject_launch_or_collection() {
    let dir = tempdir().unwrap();
    let rt = runtime(dir.path());
    let s = rt.open_memory().await.unwrap();
    let (status, view) = execute(&s, json!({"command":"printf ready", "yield_ms":70000})).await;
    assert_eq!(status, ToolStatus::Ok, "{view}");
    assert!(view.contains("ready"));
    let id = start(&s, "read line; echo received-$line").await;
    let (status, view) = execute(
        &s,
        json!({"command_id":id, "stdin":"ok\n", "yield_ms":70000}),
    )
    .await;
    assert_eq!(status, ToolStatus::Ok, "{view}");
    assert!(view.contains("received-ok"));
    s.close().await.unwrap();
}

#[tokio::test]
async fn managed_input_and_collection_are_scoped_to_the_open_session() {
    let dir = tempdir().unwrap();
    let rt = runtime(dir.path());
    let path = dir.path().join("session.db");
    let s = rt.open_or_create(&path).await.unwrap();
    let other = rt.open_memory().await.unwrap();
    let (status, view) = execute(&s, json!({"command":"cat", "stdin":"hello"})).await;
    assert_eq!(status, ToolStatus::Error);
    assert!(
        view.contains("command_id") && view.contains("yield_ms"),
        "{view}"
    );
    let id = start(&s, "printf ready; cat; printf done; exit 7").await;
    let handle = id.parse().unwrap();
    assert_eq!(s.commands()[0].id, handle);
    assert!(other.commands().is_empty());
    assert!(!other.request_command_stop(handle));
    let poll = json!({"command_id":id, "yield_ms":0});
    assert_eq!(execute(&other, poll.clone()).await.0, ToolStatus::Error);
    for command in ["poll", "status"] {
        let (status, view) = execute(&s, json!({"command_id": id, "command": command})).await;
        assert_eq!(status, ToolStatus::Error);
        assert!(
            view.contains(r#"send only {"command_id":"<id>"}"#),
            "{view}"
        );
    }
    assert_eq!(execute(&s, poll.clone()).await.0, ToolStatus::Yielded);
    let (_, view) = execute(
        &s,
        json!({"command_id":id, "stdin":"hello\n", "yield_ms":50}),
    )
    .await;
    assert!(view.contains("Running:"), "{view}");
    let (status, view) = execute(&s, json!({"command_id":id, "stdin":"", "yield_ms":3000})).await;
    assert_eq!(status, ToolStatus::Error);
    assert!(
        view.contains("readyhello\ndone") && view.contains('7'),
        "{view}"
    );
    assert!(s.commands().is_empty());
    assert!(!s.request_command_stop(handle));
    assert_eq!(execute(&s, poll.clone()).await.0, ToolStatus::Error);
    let id = start(&s, "sleep 60").await;
    let (status, view) = execute(&s, json!({"command_id":id, "stop":true,"yield_ms":3000})).await;
    assert_eq!(status, ToolStatus::Interrupted);
    assert!(view.contains("cancelled"), "{view}");
    other.close().await.unwrap();
    s.close().await.unwrap();
    let reopened = rt.open_existing(&path).await.unwrap();
    assert!(reopened.commands().is_empty());
    assert!(!reopened.request_command_stop(handle));
    assert_eq!(execute(&reopened, poll).await.0, ToolStatus::Error);
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn interrupting_a_wait_does_not_stop_a_yielded_command() {
    let dir = tempdir().unwrap();
    let s = runtime(dir.path()).open_memory().await.unwrap();
    let id = start(&s, "read x; echo received-$x").await;
    let mut observer = s.observe();
    let wait = s
        .run_tool(shell(json!({"command_id":id, "yield_ms":60000})))
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            if let Notice::Committed(record) = observer.recv().await.unwrap()
                && matches!(record.entry, Entry::OperatorStarted { .. })
            {
                break;
            }
        }
        wait.request_stop().await.unwrap();
        wait.wait().await.unwrap();
    })
    .await
    .unwrap();
    let (status, view) = execute(&s, json!({"command_id":id,"stdin":"ok\n","yield_ms":3000})).await;
    assert_eq!(status, ToolStatus::Ok);
    assert!(view.contains("received-ok"), "{view}");
    s.close().await.unwrap();
}

#[tokio::test]
async fn yielding_does_not_reset_the_deadline_or_block_on_full_pipes() {
    let dir = tempdir().unwrap();
    let s = runtime(dir.path()).open_memory().await.unwrap();
    let (_, view) = execute(
        &s,
        json!({"command":"printf started; sleep 60","yield_ms":0,"timeout_secs":0.3}),
    )
    .await;
    let id = view
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Running: command_id=")
        .unwrap();
    let (status, view) = execute(&s, json!({"command_id":id,"yield_ms":3000})).await;
    assert_eq!(status, ToolStatus::Error);
    assert!(
        view.contains("timed out") && view.contains("started"),
        "{view}"
    );
    let id = start(
        &s,
        "head -c 500000 /dev/zero | tr '\\000' x; head -c 65536 >/dev/null; echo finished",
    )
    .await;
    let (status, view) = execute(
        &s,
        json!({"command_id":id,"stdin":"x".repeat(65536),"yield_ms":3000}),
    )
    .await;
    assert_eq!(status, ToolStatus::Ok);
    let path = super::bash::spill(&view).unwrap();
    let log = std::fs::read(path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(log.len(), 500_009);
    assert!(log.ends_with(b"finished\n"));
    assert!(view.len() <= 16 * 1024 && view.trim_end().ends_with("finished"));
    s.close().await.unwrap();
}

#[tokio::test]
async fn session_close_reaps_running_commands_and_their_groups() {
    use rustix::{
        io::Errno,
        process::{Pid, test_kill_process_group},
    };
    let dir = tempdir().unwrap();
    let s = runtime(dir.path()).open_memory().await.unwrap();
    let id = start(&s, "echo $$; sleep 60 & wait").await;
    let pid = timeout(Duration::from_secs(4), async {
        loop {
            let (_, view) = execute(&s, json!({"command_id":id,"yield_ms":30})).await;
            if let Some(pid) = view.lines().find_map(|s| s.trim().parse::<i32>().ok()) {
                break pid;
            }
        }
    })
    .await
    .unwrap();
    let report = timeout(Duration::from_secs(4), s.close())
        .await
        .unwrap()
        .unwrap();
    assert!(report.cleanup_errors.is_empty(), "{report:?}");
    assert_eq!(
        test_kill_process_group(Pid::from_raw(pid).unwrap()),
        Err(Errno::SRCH)
    );
}
