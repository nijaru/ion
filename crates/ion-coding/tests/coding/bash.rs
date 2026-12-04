use ion_coding::BashTool;
use ion_runtime::ToolOutput;

use super::*;

#[tokio::test]
async fn bash_times_out_and_cancel_reaps() {
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};

    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let bash = BashTool::new(cwd.into());
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        bash.execute(
            json!({
                "command":"printf '%s' $$ > timed; exec sleep 30", "timeout_secs": 0.5
            }),
            ctx(cwd, 1024),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(out.is_error);
    assert!(out.model_view.contains("timed out"));
    let pid = |name| {
        std::fs::read_to_string(cwd.join(name))
            .unwrap()
            .parse::<i32>()
            .unwrap()
    };
    assert_eq!(kill(Pid::from_raw(pid("timed")), None), Err(Errno::ESRCH));

    let ctx = ctx(cwd, 1024);
    let cancel = ctx.cancel.clone();
    let run = bash.execute(
        json!({"command":"printf '%s' $$ > running; exec sleep 30"}),
        ctx,
    );
    let signal = async {
        loop {
            if std::fs::read_to_string(cwd.join("running")).is_ok_and(|s| !s.is_empty()) {
                cancel.cancel();
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let (out, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, signal) })
            .await
            .unwrap();
    let ToolOutput {
        is_error,
        model_view,
        ..
    } = out.unwrap();
    assert!(is_error && model_view.contains("cancelled"));
    assert_eq!(kill(Pid::from_raw(pid("running")), None), Err(Errno::ESRCH));
}

#[tokio::test]
async fn bash_capture_keeps_exact_bytes_and_prioritizes_stderr() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let bash = BashTool::new(cwd.into());
    let out = bash.execute(json!({
        "command":"printf 'important diagnostic\n' >&2; printf 'HEAD'; head -c 100000 /dev/zero; printf 'TAIL'; exit 3"
    }), ctx(cwd, 128)).await.unwrap();
    assert!(out.is_error);
    assert!(out.model_view.contains("important diagnostic"));
    assert!(out.model_view.len() <= 128);
    use std::io::{Read, Seek};

    let mut capture = out.capture.unwrap();
    assert!(capture.complete);
    capture.file.rewind().unwrap();
    let mut raw = Vec::new();
    capture.file.read_to_end(&mut raw).unwrap();
    assert_eq!(capture.bytes, raw.len());
    assert_eq!(raw.len(), 100_029);
    assert_eq!(raw.iter().filter(|&&b| b == 0).count(), 100_000);
}

#[tokio::test]
async fn bash_artifact_caps_follow_storage_without_losing_preview_tail() {
    use ion_runtime::Notice;
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let cwd = dir.path();
    for (in_memory, mib) in [(true, 2), (false, 32)] {
        let bytes = mib * 1024 * 1024;
        let rt = Runtime::builder(
            ScriptedProvider::new([
                calls(vec![call(
                    "a",
                    "bash",
                    json!({"command": format!("head -c {bytes} /dev/zero; printf END")}),
                )]),
                say("done"),
            ]),
            model(),
        )
        .tools(vec![Arc::new(BashTool::new(cwd.into()))])
        .build()
        .unwrap();
        let s = if in_memory {
            rt.open_memory().await.unwrap()
        } else {
            rt.open_or_create(cwd.join("capture.db")).await.unwrap()
        };
        let mut observer = s.observe();
        assert_eq!(s.prompt("capture").await.unwrap().text, "done");
        let span = loop {
            let event = tokio::time::timeout(Duration::from_secs(3), observer.recv())
                .await
                .unwrap()
                .unwrap();
            if let Notice::Committed(rec) = event
                && let Entry::ToolResult {
                    artifact,
                    model_view,
                    ..
                } = rec.entry
            {
                assert!(model_view.ends_with("END"));
                break artifact.unwrap();
            }
        };
        assert!(!span.complete);
        assert_eq!(span.bytes, bytes as u64);
        let mut hash = Sha256::new();
        let buf = [0_u8; 64 * 1024];
        for _ in 0..bytes / buf.len() {
            hash.update(buf);
        }
        assert_eq!(span.sha256, <[u8; 32]>::from(hash.finalize()));
        if !in_memory {
            assert_eq!(
                s.history()
                    .unwrap()
                    .artifact_slice(&span.id, 65_530, 20)
                    .unwrap(),
                [0; 20],
            );
        }
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn bash_scrubs_provider_credentials() {
    const CHILD: &str = "ION_BASH_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "bash::bash_scrubs_provider_credentials"])
            .env(CHILD, "fixture")
            .env("OPENAI_API_KEY", "builtin-secret")
            .env("CUSTOM_ROUTE_KEY", "route-secret")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        return;
    }
    let dir = tempdir().unwrap();
    let tool = BashTool::with_scrub_env(dir.path().into(), vec!["CUSTOM_ROUTE_KEY".into()]);
    let out = tool.execute(
        json!({"command": "test -z \"${OPENAI_API_KEY+x}${CUSTOM_ROUTE_KEY+x}\" && test \"$ION_BASH_TEST_CHILD\" = fixture"}),
        ctx(dir.path(), 1024),
    ).await.unwrap();
    assert!(!out.is_error, "{}", out.model_view);
}

#[tokio::test]
async fn leader_exit_terminates_background_members_that_hold_the_pipes() {
    let dir = tempdir().unwrap();
    let tool = BashTool::default();
    let args = json!({"command":"sleep 30 & printf 'leader done\\n'"});
    let out = tokio::time::timeout(
        Duration::from_secs(2),
        tool.execute(args, ctx(dir.path(), 1024)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!out.is_error);
    assert!(out.model_view.contains("leader done"));
}
