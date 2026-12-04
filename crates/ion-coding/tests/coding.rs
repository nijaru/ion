#![allow(clippy::unwrap_used, clippy::expect_used)]

#[cfg(unix)]
#[path = "coding/bash.rs"]
mod bash;

use std::path::Path;
#[cfg(unix)]
use std::time::Duration;

use ion_coding::{EditTool, ReadTool, WriteTool};
use ion_runtime::{CancellationToken, Tool, ToolContext};
#[cfg(unix)]
use ion_runtime::{
    ContentPart, Entry, ModelId, ModelRef, ProviderId, Response, Runtime, ScriptedProvider, Seq,
    StopReason, ToolStatus, TurnOutcome, Usage,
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
    ToolContext::new(cwd.into(), CancellationToken::new(), byte_budget)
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
        .cwd(dir.path())
        .tools(ion_coding::tools())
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
async fn default_tools_share_the_child_cwd_and_create_durable_parent_directories() {
    let root = tempdir().unwrap();
    let cwd = root.path().join("child");
    std::fs::create_dir(&cwd).unwrap();
    let tools = ion_runtime::ToolCatalog::new(ion_coding::tools()).unwrap();
    for (name, args) in [
        (
            "write",
            json!({"path":"one/two/test", "content":"before\n"}),
        ),
        (
            "edit",
            json!({"path":"one/two/test", "edits":[{"old_text":"before","new_text":"after"}]}),
        ),
        ("read", json!({"path":"one/two/test"})),
        ("bash", json!({"command":"cat one/two/test"})),
    ] {
        let out = tools
            .get(name)
            .unwrap()
            .execute(args, ctx(&cwd, 4096))
            .await
            .unwrap();
        assert!(!out.is_error);
        if name == "read" || name == "bash" {
            assert!(out.model_view.contains("after"));
        }
    }
    assert_eq!(std::fs::read(cwd.join("one/two/test")).unwrap(), b"after\n");
    assert!(!root.path().join("one").exists());
}

#[tokio::test]
async fn read_and_edit_reject_oversized_sparse_files() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("big");
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(64 * 1024 * 1024 + 1).unwrap();
    let err = ReadTool::default()
        .execute(json!({"path":"big","limit":1}), ctx(dir.path(), 1024))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("exceeds"));
    file.set_len(16 * 1024 * 1024 + 1).unwrap();
    let err = EditTool::default()
        .execute(
            json!({"path":"big", "edits":[{"old_text":"a","new_text":"b"}]}),
            ctx(dir.path(), 1024),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("exceeds"));
}
