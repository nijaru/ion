#![allow(clippy::unwrap_used, clippy::expect_used)]

#[cfg(unix)]
#[path = "coding/bash.rs"]
mod bash;
#[cfg(unix)]
#[path = "coding/managed.rs"]
mod managed;

use std::path::Path;
#[cfg(unix)]
use std::time::Duration;

use ion_agent::{CancellationToken, Tool, ToolContext, ToolError};
#[cfg(unix)]
use ion_agent::{
    ContentPart, Entry, ModelId, ModelRef, ProviderId, Response, Runtime, ScriptedProvider, Seq,
    StopReason, ToolStatus, TurnOutcome, Usage,
};
use ion_harness::{EditTool, ReadTool, WriteTool};
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::tempdir;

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
        replay: None,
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
async fn read_sends_large_pngs_and_rejects_oversized_attachments() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let mut png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aO9sAAAAASUVORK5CYII=").unwrap();
    let mut chunk = b"tEXtComment\0".to_vec();
    chunk.resize(64 * 1024, b'x');
    let crc = !chunk.iter().fold(u32::MAX, |crc, &b| {
        (0..8).fold(crc ^ u32::from(b), |n, _| {
            (n >> 1) ^ (0xedb8_8320 * (n & 1))
        })
    });
    let len = ((chunk.len() - 4) as u32).to_be_bytes();
    png.splice(
        png.len() - 12..png.len() - 12,
        len.into_iter().chain(chunk).chain(crc.to_be_bytes()),
    );
    std::fs::write(dir.path().join("shot.png"), &png).unwrap();
    let path = dir.path().join("huge.png");
    std::fs::write(&path, &png).unwrap();
    let limit = ion_agent::TOOL_IMAGE_BYTES;
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(((limit - "image/png".len()) / 4 * 3 + 1) as u64)
        .unwrap();

    let script = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("a", "read", json!({"path":"shot.png"})),
            call("b", "read", json!({"path":"huge.png"})),
        ]),
        say("done"),
    ]));
    let s = Runtime::builder(script.clone(), model())
        .cwd(dir.path())
        .tools(vec![Arc::new(ReadTool::default())])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    assert_eq!(s.prompt("inspect screenshots").await.unwrap().text, "done");
    let req = &script.requests()[1];
    let [
        ContentPart::ToolResult {
            text,
            images,
            is_error: false,
            ..
        },
    ] = &req.messages[2].parts[..]
    else {
        panic!("expected attached PNG");
    };
    assert!(text.contains("Read image \"shot.png\""));
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].media_type, "image/png");
    assert_eq!(STANDARD.decode(&images[0].data_b64).unwrap(), png);
    assert!(
        matches!(&req.messages[3].parts[..], [ContentPart::ToolResult { text, images, is_error: true, .. }]
        if images.is_empty() && text.contains("encoded attachment limit") && text.contains("Resize or compress") && !text.contains("Read image "))
    );
    s.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn repair_and_read_artifacts_across_writer_handoff() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("config");
    let db = dir.path().join("session.db");
    let script = ScriptedProvider::new([
        calls(vec![call(
            "init",
            "write",
            json!({"path":"config", "content":"mode=broken\n"}),
        )]),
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
        .tools(ion_harness::tools())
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
    assert_eq!(artifacts.len(), 3);
    assert_eq!(artifacts[0].0, "write");
    assert_eq!(artifacts[1].0, "edit");
    let diff = std::str::from_utf8(&artifacts[1].2).unwrap();
    assert!(diff.contains("-mode=broken\n+mode=ready\n"), "{diff}");
    assert_eq!(artifacts[2].0, "bash");
    assert_eq!(artifacts[2].2, b"mode=ready\n");
    assert!(s.close().await.unwrap().cleanup_errors.is_empty());

    let s = rt.open_existing(&db).await.unwrap();
    assert_eq!(s.wait(out.turn).await.unwrap(), out);
    assert_eq!(s.prompt("Confirm.").await.unwrap().text, "Still ready.");
    assert!(h.rev().unwrap() > rev);
    assert!(!h.page(rev, 32).unwrap().is_empty());
    assert_eq!(
        h.artifact_slice(&artifacts[0].1, 0, 64).unwrap(),
        b"mode=broken\n"
    );
    assert_eq!(
        h.artifact_slice(&artifacts[2].1, 0, 64).unwrap(),
        b"mode=ready\n"
    );
    s.close().await.unwrap();
}

#[test]
fn fresh_calls_normalize_common_spellings_but_keep_conflicts_for_validation() {
    let cases: &[(&dyn Tool, _, _)] = &[
        (
            &ReadTool::default(),
            json!({"file_path":"@types/会議　メモ.md","start_line":3}),
            json!({"path":"@types/会議　メモ.md","offset":3}),
        ),
        (
            &WriteTool::default(),
            json!({"file_path":"x","content":"text"}),
            json!({"path":"x","content":"text"}),
        ),
        (
            &ion_harness::BashTool::default(),
            json!({"cmd":"pwd","timeout":2}),
            json!({"command":"pwd","timeout_secs":2}),
        ),
    ];
    for (tool, input, expected) in cases {
        let mut args = input.clone();
        tool.prepare_args(&mut args);
        assert_eq!(&args, expected);
        let mut conflict = input.clone();
        conflict
            .as_object_mut()
            .unwrap()
            .extend(expected.as_object().unwrap().clone());
        let before = conflict.clone();
        tool.prepare_args(&mut conflict);
        assert_eq!(conflict, before);
    }
}

#[tokio::test]
async fn direct_tools_reject_unknown_arguments_before_effects() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("file");
    std::fs::write(&path, "original").unwrap();
    let write = WriteTool::default();
    let edit = EditTool::default();
    let read = ReadTool::default();
    let bash = ion_harness::BashTool::default();
    let cases: &[(&dyn Tool, serde_json::Value)] = &[
        (
            &write,
            json!({"path":"file","content":"changed","baseDigest":"stale"}),
        ),
        (
            &edit,
            json!({"path":"file","edits":[{"old_text":"original","new_text":"new"}],"baseDigest":"stale"}),
        ),
        (
            &edit,
            json!({"path":"file","edits":[{"old_text":"original","new_text":"new","replace_all":true}]}),
        ),
        (&read, json!({"path":"file","byteOffset":2})),
        (&bash, json!({"command":"echo changed > file","timeout":1})),
    ];
    for (tool, args) in cases {
        let result = tool.execute(args.clone(), ctx(cwd, 1024)).await;
        assert!(
            matches!(result, Err(ToolError::InvalidArgs(_))),
            "{args}: {result:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
    }
}

#[tokio::test]
async fn write_creates_and_replaces_files_with_optional_digest_guard() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let write = WriteTool::new(cwd.into());
    let name = "nested/parent/file";
    let path = cwd.join(name);
    let guarded =
        json!({"path":name,"content":"first","base_digest":format!("{:x}", Sha256::digest(b""))});
    assert!(write.execute(guarded, ctx(cwd, 1024)).await.is_err());
    assert!(!cwd.join("nested").exists());
    let put = |content| write.execute(json!({"path":name,"content":content}), ctx(cwd, 1024));
    let first = put("first").await.unwrap();
    assert_eq!(first.model_view, "Wrote 5 bytes to \"nested/parent/file\".");
    assert_eq!(std::fs::read(&path).unwrap(), b"first");
    #[cfg(unix)]
    let old = std::fs::File::open(&path).unwrap();
    let second = put("second").await.unwrap();
    assert_eq!(first.raw.unwrap(), b"first");
    assert_eq!(second.raw.unwrap(), b"second");
    assert!(!second.raw_truncated);
    assert_eq!(std::fs::read(&path).unwrap(), b"second");
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut bytes = Vec::new();
        (&old).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"first");
    }

    let base = format!("{:x}", Sha256::digest(b"second"));
    write
        .execute(
            json!({"path":name,"content":"next","base_digest":base}),
            ctx(cwd, 1024),
        )
        .await
        .unwrap();
    let err = write
        .execute(
            json!({"path":name,"content":"bad","base_digest":base}),
            ctx(cwd, 1024),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::Failed(msg) if msg == "base digest mismatch"));
    assert_eq!(std::fs::read(&path).unwrap(), b"next");
    assert_eq!(
        std::fs::read_dir(cwd.join("nested/parent"))
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn write_bounds_the_artifact_without_clipping_the_receipt_or_file() {
    let dir = tempdir().unwrap();
    let content = format!("x{}", "🦀".repeat(70_000));
    let out = WriteTool::default()
        .execute(
            json!({"path":"file", "content":content}),
            ctx(dir.path(), 1024),
        )
        .await
        .unwrap();
    assert!(out.raw_truncated && !out.truncated);
    let raw = out.raw.unwrap();
    assert_eq!(raw.len(), content.floor_char_boundary(256 * 1024));
    assert!(content.starts_with(std::str::from_utf8(&raw).unwrap()));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("file")).unwrap(),
        content
    );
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
    assert!(
        diff.contains("+delta") && diff.contains("untouched"),
        "{diff}"
    );
    assert!(
        out.model_view.contains("+delta") && out.model_view.contains("+done"),
        "{}",
        out.model_view
    );
    assert!(!out.model_view.contains("untouched"), "{}", out.model_view);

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
async fn read_caps_explicit_line_limits_and_resumes_after_the_last_visible_line() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("file"),
        format!("skip\n{}last", "x\n".repeat(2000)),
    )
    .unwrap();
    let read = ReadTool::new(cwd.into());
    for args in [
        json!({"path":"file", "offset":2, "limit":3000}),
        json!({"path":"file", "byte_offset":5, "limit":3000}),
    ] {
        let out = read.execute(args, ctx(cwd, 50 * 1024)).await.unwrap();
        let (header, page) = out.model_view.split_once('\n').unwrap();
        assert!(
            header.ends_with("lines 2-2001 of 2002 next_line=2002"),
            "{header}"
        );
        assert_eq!(page, "x\n".repeat(2000));
    }
    let out = read
        .execute(json!({"path":"file", "offset":2002}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert!(out.model_view.ends_with("\nlast"));
}

#[tokio::test]
async fn read_keeps_a_complete_page_before_spending_bytes_on_range_labels() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let line = format!("{}\n", "🦀".repeat(20));
    let src = format!("{line}last");
    std::fs::write(cwd.join("file"), &src).unwrap();
    let read = ReadTool::default();
    let digest = format!("sha256={:x}", Sha256::digest(&src));
    for expected in [
        format!("{digest} next_line=2\n{line}"),
        format!("next_line=2\n{line}"),
    ] {
        let out = read
            .execute(json!({"path":"file", "limit":1}), ctx(cwd, expected.len()))
            .await
            .unwrap();
        assert_eq!(out.model_view, expected);
    }
    let out = read
        .execute(json!({"path":"file"}), ctx(cwd, src.len()))
        .await
        .unwrap();
    assert_eq!(out.model_view, src);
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
    assert!(out.truncated);
    assert!(out.model_view.contains("next_line=3\nsecond\n"));
    let last = read
        .execute(json!({"path":"file","offset":3,"limit":1}), ctx(cwd, 200))
        .await
        .unwrap();
    assert!(!last.truncated);
    assert!(!last.model_view.contains("next_line="));
    assert!(last.model_view.ends_with("third\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn read_and_edit_reject_fifo_without_a_writer() {
    let dir = tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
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
    assert!(out.model_view.len() <= 1024);
    assert!(out.model_view.contains("-original\n+🦀"));
    assert!(out.model_view.ends_with("[diff cut; read file]"));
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
    let tools = ion_agent::ToolCatalog::new(ion_harness::tools()).unwrap();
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
        assert!(!out.is_error());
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
