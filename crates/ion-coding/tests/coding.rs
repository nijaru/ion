#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use ion_coding::BashTool;
use ion_coding::{EditTool, ReadTool, WriteTool};
use ion_runtime::{CancellationToken, Tool, ToolContext};
#[cfg(unix)]
use ion_runtime::{
    ContentPart, Entry, ModelId, ModelRef, ProviderId, Response, Runtime, ScriptedProvider, Seq,
    StopReason, ToolOutput, ToolStatus, TurnOutcome, Usage,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::tempdir;
use tokio::sync::Barrier;

#[cfg(unix)]
fn model() -> ModelRef {
    ModelRef {
        provider: ProviderId("script".into()),
        model: ModelId("test".into()),
    }
}

#[cfg(unix)]
fn say(s: &str) -> Response {
    Response {
        parts: vec![ContentPart::Text(s.into())],
        stop: StopReason::EndTurn,
        usage: Some(Usage {
            input: 3,
            output: 1,
            ..Usage::default()
        }),
        response_id: None,
    }
}

#[cfg(unix)]
fn call(id: &str, name: &str, args: serde_json::Value) -> ContentPart {
    ContentPart::ToolCall {
        id: id.into(),
        name: name.into(),
        args,
    }
}

#[cfg(unix)]
fn calls(parts: Vec<ContentPart>) -> Response {
    Response {
        parts,
        stop: StopReason::ToolUse,
        usage: None,
        response_id: None,
    }
}

fn ctx(cwd: &Path, byte_budget: usize) -> ToolContext {
    ToolContext {
        cwd: cwd.into(),
        cancel: CancellationToken::new(),
        byte_budget,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn repair_and_read_artifacts_across_writer_handoff() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("config");
    let db = dir.path().join("session.db");
    std::fs::write(&file, b"mode=broken\n").unwrap();
    let script = ScriptedProvider::new([
        calls(vec![call("a", "read", json!({"path":"config"}))]),
        calls(vec![call(
            "b",
            "edit",
            json!({
                "path":"config", "edits":[{"old_text":"mode=broken","new_text":"mode=ready"}]
            }),
        )]),
        calls(vec![call(
            "c",
            "bash",
            json!({
                "command":"grep -qx mode=ready config && cat config"
            }),
        )]),
        say("Repaired."),
        say("Still ready."),
    ]);
    let rt = Runtime::builder(script, model())
        .tools(ion_coding::tools(dir.path().into()))
        .build()
        .unwrap();
    let s = rt.open_or_create(&db).await.unwrap();
    let h = s.history().unwrap();
    let out = s.prompt("Repair the configuration.").await.unwrap();
    assert_eq!(out.outcome, TurnOutcome::Completed);
    assert_eq!(out.text, "Repaired.");
    assert_eq!(std::fs::read(file).unwrap(), b"mode=ready\n");

    let rev = h.rev().unwrap();
    let mut artifacts = Vec::new();
    for rec in h.page(Seq(0), 128).unwrap() {
        if let Entry::ToolResult {
            tool,
            status,
            artifact,
            ..
        } = rec.entry
        {
            assert_eq!(status, ToolStatus::Ok);
            if let Some(span) = artifact {
                assert!(span.complete);
                let bytes = h.artifact_slice(&span.id, 0, span.bytes as usize).unwrap();
                let hash: [u8; 32] = Sha256::digest(&bytes).into();
                assert_eq!(hash, span.sha256);
                artifacts.push((tool, span.id, bytes));
            }
        }
    }
    assert_eq!(artifacts.len(), 2);
    assert_eq!(artifacts[0].0, "edit");
    let diff = std::str::from_utf8(&artifacts[0].2).unwrap();
    assert!(diff.contains("-mode=broken\n+mode=ready\n"), "{diff}");
    assert_eq!(artifacts[1].0, "bash");
    assert_eq!(artifacts[1].2, b"mode=ready\n");
    assert!(s.close().await.unwrap().cleanup_errors.is_empty());

    let s = rt.open_existing(&db).await.unwrap();
    assert_eq!(s.wait(out.turn).await.unwrap(), out);
    assert_eq!(s.prompt("Confirm.").await.unwrap().text, "Still ready.");
    assert!(h.rev().unwrap() > rev);
    assert!(!h.page(rev, 32).unwrap().is_empty());
    assert_eq!(
        h.artifact_slice(&artifacts[1].1, 0, 64).unwrap(),
        b"mode=ready\n"
    );
    s.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn atomic_no_clobber_and_digest_collision() {
    let dir = tempdir().unwrap();
    let cwd = dir.path().to_owned();
    let gate = Barrier::new(2);
    let write = WriteTool::new(cwd.clone());
    let run = |content: &'static str| {
        let gate = &gate;
        let cwd = &cwd;
        let write = &write;
        async move {
            gate.wait().await;
            write
                .execute(json!({"path":"file","content":content}), ctx(cwd, 1024))
                .await
        }
    };
    let (a, b) = tokio::join!(run("first"), run("second"));
    assert_ne!(a.is_ok(), b.is_ok());
    let path = cwd.join("file");
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(
        bytes,
        if a.is_ok() {
            b"first".as_slice()
        } else {
            b"second"
        }
    );
    assert_eq!(std::fs::read_dir(&cwd).unwrap().count(), 1);

    let base = format!("{:x}", Sha256::digest(&bytes));
    assert!(
        write
            .execute(
                json!({"path":"file","content":"bad","base_digest":"stale","unconditional":true}),
                ctx(&cwd, 1024)
            )
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    write
        .execute(
            json!({"path":"file","content":"next","base_digest":base}),
            ctx(&cwd, 1024),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"next");
    assert_eq!(std::fs::read_dir(&cwd).unwrap().count(), 1);
}

#[tokio::test]
async fn edit_preserves_bom_crlf_and_untouched_bytes() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("file");
    let before = b"\xef\xbb\xbfalpha  \r\nbeta\t\r\n untouched \nlast";
    std::fs::write(&path, before).unwrap();
    let edit = EditTool::new(cwd.into());
    let out = edit
        .execute(
            json!({"path":"file","edits":[
                {"old_text":"alpha\nbeta","new_text":"gamma\ndelta"},
                {"old_text":"last","new_text":"done"}
            ]}),
            ctx(cwd, 1024),
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"\xef\xbb\xbfgamma\r\ndelta\r\n untouched \ndone"
    );
    let diff = String::from_utf8(out.raw.unwrap()).unwrap();
    assert!(diff.contains("+delta"), "{diff}");

    std::fs::write(&path, b"first\r\nsecond\r\n").unwrap();
    edit.execute(
        json!({"path":"file","edits":[{"old_text":"\nsecond","new_text":"\nthird"}]}),
        ctx(cwd, 1024),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"first\r\nthird\r\n");

    std::fs::write(&path, b"aaaa\n").unwrap();
    for edits in [
        json!([{"old_text":"aaa","new_text":"x"}]),
        json!([{"old_text":"aaaa","new_text":"x"},{"old_text":"aaaa\n","new_text":"y"}]),
    ] {
        assert!(
            edit.execute(json!({"path":"file","edits":edits}), ctx(cwd, 1024))
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"aaaa\n");
    }
}

#[tokio::test]
async fn read_paginates_at_utf8_boundaries_and_hashes_whole_file() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let src = format!("{}\nsecond\nthird\n", "🦀".repeat(300));
    std::fs::write(cwd.join("file"), &src).unwrap();
    let read = ReadTool::new(cwd.into());
    let out = read
        .execute(json!({"path":"file"}), ctx(cwd, 200))
        .await
        .unwrap();
    assert!(out.model_view.len() <= 200);
    assert!(
        out.model_view
            .contains(&format!("sha256={:x}", Sha256::digest(&src)))
    );
    let mut offset = 0;
    let mut line = String::new();
    let mut out = out;
    loop {
        let (header, data) = out.model_view.split_once('\n').unwrap();
        line.push_str(data);
        let Some((before, after)) = header.split_once(" next_byte_offset=") else {
            assert!(header.contains("next_line=2"));
            break;
        };
        assert!(before.ends_with("next_line=1"));
        let next = after.parse::<usize>().unwrap();
        assert_eq!(next, offset + data.len());
        assert!(next > offset && src.is_char_boundary(next));
        offset = next;
        out = read
            .execute(
                json!({"path":"file","byte_offset":offset,"limit":1}),
                ctx(cwd, 200),
            )
            .await
            .unwrap();
    }
    assert_eq!(line, src.split_inclusive('\n').next().unwrap());
    let out = read
        .execute(json!({"path":"file","offset":2,"limit":1}), ctx(cwd, 200))
        .await
        .unwrap();
    assert!(out.model_view.contains("next_line=3\nsecond\n"));
}

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
#[tokio::test]
async fn read_and_edit_reject_fifo_without_a_writer() {
    use nix::{sys::stat::Mode, unistd::mkfifo};

    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("fifo");
    mkfifo(&path, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let read = ReadTool::new(cwd.into());
    let edit = EditTool::new(cwd.into());
    let run = async {
        assert!(
            read.execute(json!({"path":"fifo"}), ctx(cwd, 1024))
                .await
                .is_err()
        );
        assert!(
            edit.execute(
                json!({
                    "path":"fifo", "edits":[{"old_text":"a","new_text":"b"}],
                }),
                ctx(cwd, 1024)
            )
            .await
            .is_err()
        );
    };
    tokio::time::timeout(Duration::from_secs(3), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn large_edit_diff_has_a_bounded_utf8_artifact() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("file");
    std::fs::write(&path, b"original\n").unwrap();
    let out = EditTool::new(cwd.into()).execute(
        json!({"path":"file","edits":[{"old_text":"original","new_text":"🦀".repeat(100_000)}]}),
        ctx(cwd, 1024),
    ).await.unwrap();
    assert!(out.raw_truncated);
    let raw = String::from_utf8(out.raw.unwrap()).unwrap();
    assert!(raw.len() <= 256 * 1024);
    assert!(raw.ends_with("[diff truncated at 256 KiB]\n"));
    assert_eq!(std::fs::metadata(path).unwrap().len(), 400_001);
}

#[cfg(unix)]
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
