#![allow(clippy::unwrap_used)]

use std::{fs, path::Path};

use base64::{Engine, engine::general_purpose::STANDARD};
use ion_agent::{CancellationToken, Tool, ToolCatalog, ToolContext};
use ion_harness::{EditTool, ReadTool, WriteTool, paths};
use serde_json::json;

fn ctx(cwd: &Path) -> ToolContext {
    ToolContext::new(cwd.to_owned(), CancellationToken::new(), 4096)
}

#[tokio::test]
async fn atomic_publication_leaves_other_hard_links_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let alias = cwd.join("alias");
    fs::write(&alias, "before").unwrap();
    for (tool, args) in [
        (
            &WriteTool::default() as &dyn Tool,
            json!({"path":"file","content":"after"}),
        ),
        (
            &EditTool::default(),
            json!({"path":"file","edits":[{"old_text":"before","new_text":"after"}]}),
        ),
    ] {
        let file = cwd.join("file");
        fs::hard_link(&alias, &file).unwrap();
        tool.execute(args, ctx(cwd)).await.unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "after");
        assert_eq!(fs::read_to_string(&alias).unwrap(), "before");
        fs::remove_file(file).unwrap();
    }
}

#[test]
fn normalized_paths_and_read_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let root = Path::new("root");
    fs::create_dir(cwd.join(root)).unwrap();
    assert_eq!(
        paths::resolve(root, cwd, "@one\u{2000}two\u{a0}three\u{3000}four").unwrap(),
        cwd.join("root/@one\u{2000}two\u{a0}three\u{3000}four")
    );
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        assert_eq!(paths::resolve(root, cwd, "~").unwrap(), Path::new(&home));
        assert_eq!(
            paths::resolve(root, cwd, "~/abc").unwrap(),
            Path::new(&home).join("abc")
        );
    }
    for (raw, disk) in [
        ("shot PM.png", "shot\u{202f}PM.png"),
        ("café", "cafe\u{301}"),
        ("l'auteur", "l’auteur"),
        ("l'été", "l’e\u{301}te\u{301}"),
    ] {
        let path = cwd.join(root).join(disk);
        fs::write(&path, "ok").unwrap();
        let found = paths::resolve_read(root, cwd, raw).unwrap();
        assert_eq!(found.canonicalize().unwrap(), path.canonicalize().unwrap());
    }
    fs::write(cwd.join("root/l'auteur"), "exact").unwrap();
    assert_eq!(
        fs::read_to_string(paths::resolve_read(root, cwd, "l'auteur").unwrap()).unwrap(),
        "exact"
    );
}

#[tokio::test]
async fn at_prefixed_paths_never_target_an_unprefixed_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(cwd.join("name"), "ordinary").unwrap();
    WriteTool::default()
        .execute(json!({"path":"@name","content":"literal"}), ctx(cwd))
        .await
        .unwrap();
    EditTool::default()
        .execute(
            json!({"path":"@name","edits":[{"old_text":"literal","new_text":"edited"}]}),
            ctx(cwd),
        )
        .await
        .unwrap();
    let out = ReadTool::default()
        .execute(json!({"path":"@name"}), ctx(cwd))
        .await
        .unwrap();
    assert!(out.model_view.ends_with("edited"));
    assert_eq!(fs::read_to_string(cwd.join("name")).unwrap(), "ordinary");
}

#[tokio::test]
async fn read_discloses_spelling_fallback_but_edit_requires_the_matched_name() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let name = "a\u{a0}b’s%20";
    fs::write(cwd.join(name), "original").unwrap();
    fs::write(cwd.join("a b's%20"), "ordinary").unwrap();
    let raw = "a\u{a0}b's%20";
    let url = url::Url::from_file_path(cwd.join(raw)).unwrap();
    for path in [raw, url.as_str()] {
        let out = ReadTool::default()
            .execute(json!({"path":path}), ctx(cwd))
            .await
            .unwrap();
        assert!(out.model_view.ends_with("original"));
        let args = json!({"path":path,"edits":[{"old_text":"original","new_text":"edited"}]});
        assert!(EditTool::default().execute(args, ctx(cwd)).await.is_err());
        assert_eq!(fs::read_to_string(cwd.join(name)).unwrap(), "original");
        assert!(out.model_view.contains(name), "{}", out.model_view);
        assert_eq!(
            out.evidence.read_paths(&[]),
            [cwd.join(name).to_str().unwrap()]
        );
    }
    EditTool::default()
        .execute(
            json!({"path":name,"edits":[{"old_text":"original","new_text":"edited"}]}),
            ctx(cwd),
        )
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(cwd.join(name)).unwrap(), "edited");
    assert_eq!(
        fs::read_to_string(cwd.join("a b's%20")).unwrap(),
        "ordinary"
    );
}

#[tokio::test]
async fn directory_paths_cannot_create_files_or_block_a_corrected_write() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let base = url::Url::from_directory_path(cwd).unwrap();
    let write = WriteTool::default();
    for path in ["src/".to_owned(), "src/.".to_owned(), format!("{base}src/")] {
        let result = write
            .execute(json!({"path":path,"content":"bad"}), ctx(cwd))
            .await;
        assert!(!cwd.join("src").exists(), "{path}");
        assert!(result.is_err(), "{path}");
    }
    write
        .execute(json!({"path":"src/lib.rs","content":"ok"}), ctx(cwd))
        .await
        .unwrap();
    assert_eq!(fs::read(cwd.join("src/lib.rs")).unwrap(), b"ok");
}

#[tokio::test]
async fn invalid_file_urls_never_fall_back_to_relative_writes() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let base = url::Url::from_directory_path(cwd).unwrap();
    fs::write(cwd.join("report"), "original").unwrap();
    for path in [
        "file://elsewhere/file".to_owned(),
        format!("{base}bad%xx"),
        format!("{base}bad%+1"),
        format!("{base}trailing "),
        format!("{base}report#2"),
        format!("{base}report?draft"),
        format!(r"{base}report\draft"),
        format!("{base}a%2fb"),
        format!("{base}a%00b"),
    ] {
        let err = WriteTool::default()
            .execute(json!({"path":path,"content":"bad"}), ctx(cwd))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid local file URL"), "{err}");
    }
    assert_eq!(fs::read_to_string(cwd.join("report")).unwrap(), "original");
    assert_eq!(fs::read_dir(cwd).unwrap().count(), 1);
}

#[tokio::test]
async fn file_urls_use_the_decoded_path_once_for_every_operation() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("a b%20#2");
    let sibling = cwd.join("a%20b%2520%232");
    fs::write(&path, "original").unwrap();
    fs::write(&sibling, "literal").unwrap();
    let url = url::Url::from_file_path(&path).unwrap();
    let local = url.as_str().replacen("file://", "file://localhost", 1);
    let write = WriteTool::default();
    write
        .execute(json!({"path":local,"content":"written"}), ctx(cwd))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&sibling).unwrap(), "literal");
    assert_eq!(fs::read_to_string(&path).unwrap(), "written");
    EditTool::default()
        .execute(
            json!({"path":url.as_str(),"edits":[{"old_text":"written","new_text":"edited"}]}),
            ctx(cwd),
        )
        .await
        .unwrap();
    let read = ReadTool::default();
    for (name, expected) in [(url.as_str(), "edited"), ("a%20b%2520%232", "literal")] {
        let out = read.execute(json!({"path":name}), ctx(cwd)).await.unwrap();
        assert!(out.model_view.ends_with(expected));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn literal_unicode_spaces_win_over_normalized_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let name = "a\u{a0}b";
    let sibling = cwd.join("a b");
    fs::write(&sibling, "ordinary").unwrap();

    let write = WriteTool::default();
    write
        .execute(json!({"path":name,"content":"updated"}), ctx(cwd))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&sibling).unwrap(), "ordinary");
    let edit = EditTool::default();
    edit.execute(
        json!({"path":name,"edits":[{"old_text":"updated","new_text":"edited"}]}),
        ctx(cwd),
    )
    .await
    .unwrap();
    let read = ReadTool::default();
    let out = read.execute(json!({"path":name}), ctx(cwd)).await.unwrap();
    assert!(out.model_view.ends_with("edited"));
    fs::remove_file(cwd.join(name)).unwrap();
    let out = read.execute(json!({"path":name}), ctx(cwd)).await.unwrap();
    assert!(out.model_view.ends_with("ordinary"));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutations_follow_aliases_and_preserve_digest_guards() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir(cwd.join("sub")).unwrap();
    fs::write(cwd.join("sub/file"), "one two").unwrap();
    symlink("sub/file", cwd.join("alias")).unwrap();
    symlink("sub", cwd.join("dir-alias")).unwrap();
    let read = ReadTool::default();
    let edit = EditTool::default();
    let write = WriteTool::default();
    let out = read
        .execute(json!({"path":"alias"}), ctx(cwd))
        .await
        .unwrap();
    assert!(out.model_view.ends_with("one two"));

    let (a, b) = tokio::join!(
        edit.execute(
            json!({"path":"alias","edits":[{"old_text":"one","new_text":"first"}]}),
            ctx(cwd)
        ),
        edit.execute(
            json!({"path":"dir-alias/file","edits":[{"old_text":"two","new_text":"second"}]}),
            ctx(cwd)
        ),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(
        fs::read_to_string(cwd.join("alias")).unwrap(),
        "first second"
    );
    assert!(cwd.join("alias").symlink_metadata().unwrap().is_symlink());

    let digest = format!("{:x}", Sha256::digest(b"first second"));
    let (a, b) = tokio::join!(
        write.execute(
            json!({"path":"alias","content":"a","base_digest":digest}),
            ctx(cwd)
        ),
        write.execute(
            json!({"path":"sub/file","content":"b","base_digest":digest}),
            ctx(cwd)
        ),
    );
    assert_ne!(a.is_ok(), b.is_ok());
    assert!(
        a.err()
            .or_else(|| b.err())
            .unwrap()
            .to_string()
            .contains("base digest mismatch")
    );
    assert!(cwd.join("alias").symlink_metadata().unwrap().is_symlink());

    symlink("missing", cwd.join("dangling")).unwrap();
    assert!(
        write
            .execute(
                json!({"path":"dangling","content":"bad","base_digest":digest}),
                ctx(cwd),
            )
            .await
            .is_err()
    );
    write
        .execute(json!({"path":"dangling","content":"new"}), ctx(cwd))
        .await
        .unwrap();
    assert!(!cwd.join("missing").exists());
    assert_eq!(fs::read_to_string(cwd.join("dangling")).unwrap(), "new");
}

#[cfg(unix)]
#[tokio::test]
async fn non_regular_symlink_targets_are_rejected() {
    use std::os::unix::{fs::symlink, net::UnixListener};

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(cwd.join("fifo"))
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir(cwd.join("dir")).unwrap();
    let sock = match UnixListener::bind(cwd.join("sock")) {
        Ok(sock) => Some(sock),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => None,
        Err(err) => panic!("{err}"),
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        for special in ["fifo", "dir"]
            .into_iter()
            .chain(sock.as_ref().map(|_| "sock"))
        {
            symlink(special, cwd.join("alias")).unwrap();
            assert!(
                ReadTool::default()
                    .execute(json!({"path":"alias"}), ctx(cwd))
                    .await
                    .is_err()
            );
            assert!(
                EditTool::default()
                    .execute(
                        json!({"path":"alias","edits":[{"old_text":"a","new_text":"b"}]}),
                        ctx(cwd)
                    )
                    .await
                    .is_err()
            );
            assert!(
                WriteTool::default()
                    .execute(json!({"path":"alias","content":"bad"}), ctx(cwd))
                    .await
                    .is_err()
            );
            fs::remove_file(cwd.join("alias")).unwrap();
        }
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn atomic_replacement_respects_read_only_files() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("file");
    fs::write(&path, "original").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    let edit = EditTool::default();
    let write = WriteTool::default();
    for (tool, args) in [
        (
            &edit as &dyn Tool,
            json!({"path":"file","edits":[{"old_text":"original","new_text":"edited"}]}),
        ),
        (
            &write as &dyn Tool,
            json!({"path":"file","content":"written"}),
        ),
    ] {
        let err = tool.execute(args, ctx(cwd)).await.unwrap_err();
        assert!(err.to_string().contains("Permission denied"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        assert_eq!(fs::read_dir(cwd).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn text_mutations_reject_binary_input_before_changing_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("file");
    let edit = EditTool::default();
    let args = |new: &str| json!({"path":"file", "edits":[{"old_text":"old", "new_text":new}]});
    for bytes in [b"old\n\0", b"old\n\xff"] {
        fs::write(&path, bytes).unwrap();
        let err = edit.execute(args("new"), ctx(cwd)).await.unwrap_err();
        assert!(err.to_string().contains("binary"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    fs::write(&path, "old").unwrap();
    let err = edit.execute(args("new\0"), ctx(cwd)).await.unwrap_err();
    assert!(err.to_string().contains("NUL"), "{err}");
    assert_eq!(fs::read(&path).unwrap(), b"old");
    let err = WriteTool::default()
        .execute(json!({"path":"new/file", "content":"bad\0"}), ctx(cwd))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("NUL"), "{err}");
    assert!(!cwd.join("new").exists());
}

#[tokio::test]
async fn cancelled_edit_before_staging_reports_no_publication() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, "old").unwrap();
    let context = ctx(dir.path());
    context.cancel.cancel();
    let args = json!({"path":"file","edits":[{"old_text":"old","new_text":"new"}]});
    let out = EditTool::default().execute(args, context).await.unwrap();
    assert_eq!(out.outcome, ion_agent::ToolOutcome::Interrupted);
    assert!(out.evidence.published().is_empty());
    assert_eq!(fs::read(path).unwrap(), b"old");
}

#[tokio::test]
async fn coordinated_edits_stage_every_file_before_publishing_any() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let edit = EditTool::default();
    fs::write(cwd.join("first"), "old\r\n").unwrap();
    fs::write(cwd.join("second"), "old\n").unwrap();
    let mut request = json!({
        "path":"first", "edits":[{"old_text":"old","new_text":"new"}],
        "additional_files":[{"path":"second","edits":[{"old_text":"old","new_text":"new"}]}]
    });
    for invalid in [
        json!({"path":"./first","edits":[{"old_text":"old","new_text":"other"}]}),
        json!({"path":"second","edits":[{"old_text":"absent","new_text":"new"}]}),
        json!({"path":"second","base_digest":"stale","edits":[{"old_text":"old","new_text":"new"}]}),
        json!({"path":"missing","edits":[{"old_text":"old","new_text":"new"}]}),
        json!({"path":"missing/second","edits":[{"old_text":"old","new_text":"new"}]}),
        json!({"path":"second/","edits":[{"old_text":"old","new_text":"new"}]}),
        json!({"path":"file:///bad%2Fname","edits":[{"old_text":"old","new_text":"new"}]}),
    ] {
        let mut bad = request.clone();
        let path = invalid["path"].as_str().unwrap().to_owned();
        bad["additional_files"][0] = invalid;
        let err = edit.execute(bad, ctx(cwd)).await.unwrap_err().to_string();
        assert!(
            err.contains(&path) && err.contains("no files changed"),
            "{err}"
        );
        assert_eq!(fs::read(cwd.join("first")).unwrap(), b"old\r\n");
        assert_eq!(fs::read(cwd.join("second")).unwrap(), b"old\n");
        assert_eq!(fs::read_dir(cwd).unwrap().count(), 2);
    }
    request["additional_files"][0]["edits"] = json!({"oldText":"old","newText":"new"});
    edit.prepare_args(&mut request);
    let out = edit.execute(request, ctx(cwd)).await.unwrap();
    assert!(!out.truncated);
    let diff = String::from_utf8(out.raw.unwrap()).unwrap();
    assert!(
        diff.contains("--- first") && diff.contains("--- second"),
        "{diff}"
    );
    assert_eq!(fs::read(cwd.join("first")).unwrap(), b"new\r\n");
    assert_eq!(fs::read(cwd.join("second")).unwrap(), b"new\n");
}

#[tokio::test]
async fn edit_never_returns_a_partial_replacement_count() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, "old0 old1 old2 old3 old4 old5 old6 old7 old8 old9").unwrap();
    let edits: Vec<_> = (0..10)
        .map(|i| json!({"old_text":format!("old{i}"),"new_text":"new"}))
        .collect();
    let mut ctx = ctx(dir.path());
    ctx.byte_budget = "Replaced 1".len();
    let out = EditTool::default()
        .execute(json!({"path":"file","edits":edits}), ctx)
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(path).unwrap().matches("new").count(), 10);
    assert!(out.truncated);
    assert!(out.model_view.is_empty());
}

#[tokio::test]
async fn edit_reports_an_omitted_preview_when_only_the_receipt_fits() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("file"), "old\n").unwrap();
    let mut ctx = ctx(dir.path());
    ctx.byte_budget = "Replaced 1 block.".len();
    let args = json!({"path":"file", "edits":[{"old_text":"old","new_text":"new"}]});
    let out = EditTool::default().execute(args, ctx).await.unwrap();
    assert_eq!(out.model_view, "Replaced 1 block.");
    assert!(out.truncated);
    assert!(!out.raw_truncated);
    assert!(
        String::from_utf8(out.raw.unwrap())
            .unwrap()
            .contains("-old\n+new")
    );
}

#[tokio::test]
async fn a_large_first_edit_cannot_crowd_out_the_next_file() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for (len, clipped) in [(4000, false), (100_000, true)] {
        for name in ["first", "second"] {
            fs::write(cwd.join(name), "old\n").unwrap();
        }
        let args = json!({
            "path":"first", "edits":[{"old_text":"old","new_text":"界".repeat(len)}],
            "additional_files":[{"path":"second","edits":[{"old_text":"old","new_text":"new"}]}]
        });
        let out = EditTool::default().execute(args, ctx(cwd)).await.unwrap();
        assert_eq!(out.raw_truncated, clipped);
        assert!(out.truncated);
        if clipped {
            let raw = String::from_utf8(out.raw.unwrap()).unwrap();
            assert!(raw.len() <= 256 * 1024 && raw.ends_with("[diff truncated at 256 KiB]\n"));
        }
        assert!(out.model_view.len() <= 3072);
        let (first, second) = out.model_view.split_once("[diff cut; read file]").unwrap();
        assert!(first.contains("first") && first.contains("+界"));
        assert!(second.contains("second") && second.contains("-old\n+new"));
    }
}

#[tokio::test]
async fn edit_rejects_duplicates_across_line_endings_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("file");
    let original = "header\nhello\r\nworld\r\nhello\nworld\n";
    fs::write(&path, original).unwrap();
    for old in ["hello\nworld\n", "hello\r\nworld\r\n"] {
        let args = json!({"path":"file", "edits":[
            {"old_text":"header","new_text":"updated"},
            {"old_text":old,"new_text":"replacement"}
        ]});
        let err = EditTool::default()
            .execute(args, ctx(cwd))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("edit 2 matched 2 occurrences"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }
}

#[tokio::test]
async fn edit_counts_overlapping_matches_and_bounds_large_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    for (src, old, count) in [
        ("aaa".to_owned(), "aa".to_owned(), "2"),
        (
            "a".repeat(256 * 1024),
            "a".repeat(32 * 1024),
            "at least 100",
        ),
    ] {
        fs::write(&path, &src).unwrap();
        let args = json!({"path":"file","edits":[{"old_text":old,"new_text":"x"}]});
        let err = EditTool::default()
            .execute(args, ctx(dir.path()))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("matched {count} occurrences")),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), src);
    }
}

#[tokio::test]
async fn trimmed_edit_finds_the_only_line_match_after_repeated_prefixes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let prefix = "a".repeat(64 * 1024);
    let line = "a".repeat(8192);
    fs::write(&path, format!("{prefix}x\n{line}")).unwrap();
    let args =
        json!({"path":"file","edits":[{"old_text":format!("{line} "),"new_text":"changed"}]});
    EditTool::default()
        .execute(args, ctx(dir.path()))
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("{prefix}x\nchanged")
    );
}

#[tokio::test]
async fn boundary_skips_keep_overlapping_lines_and_final_suffixes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    for (src, old) in [("x\nx\nx", "x \nx "), ("ababa\nzababa", "aba ")] {
        fs::write(&path, src).unwrap();
        let args = json!({"path":"file","edits":[{"old_text":old,"new_text":"changed"}]});
        let err = EditTool::default()
            .execute(args, ctx(dir.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("matched 2 occurrences"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), src);
    }
}

#[tokio::test]
async fn edit_preserves_distinct_breaks_and_uses_the_local_line_ending() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("file");
    for (before, new, after) in [
        ("a\rb\nc", "", "a\r\n\nc"),
        ("a\rb\nc", "\nB", "a\r\n\nB\nc"),
        ("a\nx\r\nb", "B\nC", "a\nx\r\nB\r\nC"),
        ("a\r\nx\nb", "B\nC", "a\r\nx\nB\nC"),
        ("a\nb\rc\r\nd", "B\nC", "a\nB\rC\rc\r\nd"),
        ("a\r\nx\rb", "B\nC", "a\r\nx\rB\rC"),
    ] {
        fs::write(&path, before).unwrap();
        let args = json!({"path":"file","edits":[{"old_text":"b", "new_text":new}]});
        EditTool::default().execute(args, ctx(cwd)).await.unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), after);
    }
}

#[tokio::test]
async fn multiline_edit_keeps_mixed_endings_in_context_and_on_the_changed_line() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("file");
    let read = ReadTool::default();
    for (first, local) in [("\n", "\r\n"), ("\r\n", "\n")] {
        let original = format!("head{first}before{local}old{local}after{first}tail");
        fs::write(&path, &original).unwrap();
        let before = read
            .execute(json!({"path":"file"}), ctx(cwd))
            .await
            .unwrap();
        let (header, body) = before.model_view.split_once('\n').unwrap();
        let args = json!({"path":"file","base_digest":header.strip_prefix("sha256=").unwrap(),
            "edits":[{"old_text":body.replace("\r\n", "\n"),
                      "new_text":"head\nbefore\nnew\nextra\nafter\ntail"}]});
        EditTool::default().execute(args, ctx(cwd)).await.unwrap();
        let expected = original.replace("old", &format!("new{local}extra"));
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        let after = read
            .execute(json!({"path":"file","offset":1}), ctx(cwd))
            .await
            .unwrap();
        assert_eq!(after.model_view.split_once('\n').unwrap().1, expected);
    }
}

#[tokio::test]
async fn omitted_final_break_still_governs_insertions_on_that_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    for (header, local) in [("\n", "\r\n"), ("\r\n", "\n"), ("\r", "\r\n")] {
        for prefix in ["", "before\n", "head\nbefore\n"] {
            fs::write(
                &path,
                format!("head{header}before{header}first{local}last{local}"),
            )
            .unwrap();
            let args = json!({"path":"file","edits":[{
                "old_text":format!("{prefix}first"), "new_text":format!("{prefix}first\nsecond")
            }]});
            EditTool::default()
                .execute(args, ctx(dir.path()))
                .await
                .unwrap();
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                format!("head{header}before{header}first{local}second{local}last{local}")
            );
        }
    }
}

#[tokio::test]
async fn adjacent_changes_keep_each_lines_own_break() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    for (a, b) in [("\r\n", "\n"), ("\n", "\r\n"), ("\r", "\r\n")] {
        fs::write(&path, format!("red{a}green{b}tail")).unwrap();
        let args = json!({"path":"file","edits":[{
            "old_text":"red\ngreen\ntail", "new_text":"RED\nGREEN\ntail"
        }]});
        EditTool::default()
            .execute(args, ctx(dir.path()))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("RED{a}GREEN{b}tail")
        );
    }
}

#[tokio::test]
async fn fuzzy_edits_count_inline_and_line_end_candidates_together() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let edit = EditTool::default();
    let args = json!({"path":"file","edits":[{"old_text":"\"Run\" ","new_text":"\"Launch\" "}]});
    for other in ["Menu: “Run”", "\"Run\""] {
        let src = format!("Click “Run” to start.\n{other}\n");
        fs::write(&path, &src).unwrap();
        let err = edit
            .execute(args.clone(), ctx(dir.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("matched 2 occurrences"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), src);
    }
    // A token prefix isn't a candidate. An exact separator still wins
    // before fuzzy matching, even when another line would match loosely.
    for (quotes, menu) in [("“Run”", "“Run”ner"), ("\"Run\"", "“Run”")] {
        fs::write(&path, format!("Click {quotes} to start.\nMenu: {menu}\n")).unwrap();
        edit.execute(args.clone(), ctx(dir.path())).await.unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("Click \"Launch\" to start.\nMenu: {menu}\n")
        );
    }
}

#[tokio::test]
async fn fuzzy_edits_do_not_trim_a_separator_inside_a_line() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("lib.rs");
    let src = "pub fn preview_bytes() {}\n";
    fs::write(&path, src).unwrap();
    let edit = EditTool::default();
    for old in [
        "pub fn preview ",
        "pub fn preview\t",
        "pub fn preview\u{a0}",
    ] {
        let args = json!({"path":"lib.rs","edits":[{"old_text":old,"new_text":"fn preview"}]});
        let err = edit.execute(args, ctx(cwd)).await.unwrap_err();
        assert!(err.to_string().contains("not found; re-read"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), src);
    }
}

#[tokio::test]
async fn fuzzy_fragment_preserves_trailing_whitespace_with_or_without_final_newline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    for ending in ["\n", "\r\n", ""] {
        fs::write(&path, format!("left ‘hello’  \t{ending}")).unwrap();
        let args = json!({"path":"file","edits":[{"old_text":"'hello'","new_text":"hi"}]});
        EditTool::default()
            .execute(args, ctx(dir.path()))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("left hi  \t{ending}")
        );
    }
}

#[tokio::test]
async fn fuzzy_edits_preserve_the_boundary_before_a_whitespace_only_line() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("file");
    let edit = EditTool::default();
    fs::write(&path, "‘hello’\n  ").unwrap();
    let args = json!({"path":"file","edits":[{"old_text":"'hello'\n","new_text":"hi\n"}]});
    edit.execute(args, ctx(cwd)).await.unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "hi\n  ");

    fs::write(&path, "one\t\ntwo").unwrap();
    let args = json!({"path":"file","edits":[{"old_text":"one\n  ","new_text":"ONE\n  "}]});
    let err = edit.execute(args, ctx(cwd)).await.unwrap_err();
    assert!(err.to_string().contains("not found; re-read"), "{err}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "one\t\ntwo");
}

#[tokio::test]
async fn edits_do_not_fold_compatibility_characters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    for (src, old) in [("x²", "x2"), ("x2", "x²"), ("ﬃ", "ffi")] {
        fs::write(&path, src).unwrap();
        let args = json!({"path":"file","edits":[{"old_text":old,"new_text":"changed"}]});
        let err = EditTool::default()
            .execute(args, ctx(dir.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found; re-read"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), src);
    }
}

#[tokio::test]
async fn edit_matches_unicode_bom_and_bare_cr_and_preserves_context() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("file");
    let original = "\u{feff}keep ’ﬃ’\u{205f}− café\t\rleft ‘x’ right\rfinal";
    fs::write(&path, original).unwrap();
    let edit = EditTool::default();
    let catalog = ToolCatalog::new(vec![
        std::sync::Arc::new(edit.clone()) as std::sync::Arc<dyn Tool>
    ])
    .unwrap();
    let args = json!({"path":"file", "edits":[{"old_text":"\u{feff}keep 'ﬃ' - café\nleft 'x' right","new_text":"\u{feff}keep 'ﬃ' - café\nchanged"}]});
    catalog.validate("edit", &args).unwrap();
    catalog
        .get("edit")
        .unwrap()
        .execute(args, ctx(cwd))
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "\u{feff}keep ’ﬃ’\u{205f}− café\t\rchanged\rfinal"
    );

    fs::write(&path, "left ‘ﬃ’ right\n").unwrap();
    edit.execute(
        json!({"path":"file","edits":[{"old_text":"'ﬃ'","new_text":"'new'"}]}),
        ctx(cwd),
    )
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "left 'new' right\n");
    for (args, want) in [
        (
            json!({"path":"file","edits":[{"old_text":"left","new_text":"left"}]}),
            "edit produced no changes",
        ),
        (
            json!({"path":"file","edits":[{"old_text":"left"}]}),
            "missing field `new_text`",
        ),
        (
            json!({"path":"file","edits":[{"old_text":"left 'new'","new_text":"x"},{"old_text":"'new'","new_text":"y"}]}),
            "edits 1 and 2 overlap",
        ),
    ] {
        let err = edit.execute(args, ctx(cwd)).await.unwrap_err();
        assert!(err.to_string().contains(want), "{err}");
    }

    fs::write(&path, "‘x’ ‘x’ ‘x’").unwrap();
    let err = edit
        .execute(
            json!({"path":"file","edits":[{"old_text":"'x'","new_text":"y"}]}),
            ctx(cwd),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("edit 1 matched 3 occurrences; provide more context"),
        "{err}"
    );
}

#[tokio::test]
async fn read_rejects_byte_offsets_inside_a_character_on_cold_and_cached_pages() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let src = format!("{}🦀tail", "x".repeat(65_535));
    fs::write(cwd.join("file"), src).unwrap();
    let read = ReadTool::default();
    for offset in 65_536..=65_538 {
        let err = read
            .execute(json!({"path":"file","byte_offset":offset}), ctx(cwd))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ion_agent::ToolError::InvalidArgs(ref msg)
            if msg.contains("byte_offset") && msg.contains("UTF-8 character boundary")),
            "{err}"
        );
    }
    let out = read
        .execute(json!({"path":"file","byte_offset":65539}), ctx(cwd))
        .await
        .unwrap();
    assert!(out.model_view.ends_with("\ntail"));
}

#[tokio::test]
async fn read_classifies_images_and_rejects_binary_outside_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let read = ReadTool::default();
    let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aO9sAAAAASUVORK5CYII=").unwrap();
    let gif = STANDARD
        .decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")
        .unwrap();
    let webp = STANDARD
        .decode("UklGRiQAAABXRUJQVlA4IBgAAAAwAQCdASoBAAEAAgA0JaQAA3AA/vuUAAA=")
        .unwrap();
    let jpeg = STANDARD.decode("/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgICAgMCAgIDAwMDBAYEBAQEBAgGBgUGCQgKCgkICQkKDA8MCgsOCwkJDRENDg8QEBEQCgwSExIQEw8QEBD/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AVN//2Q==").unwrap();
    for (mime, buf) in [
        ("image/png", png.clone()),
        ("image/gif", gif),
        ("image/webp", webp),
        ("image/jpeg", jpeg),
    ] {
        for end in 0..buf.len() {
            assert_eq!(
                ion_harness::image_mime(&buf[..end]),
                None,
                "{mime} at {end}"
            );
        }
        fs::write(cwd.join("no-extension"), &buf).unwrap();
        let out = read
            .execute(json!({"path":"no-extension"}), ctx(cwd))
            .await
            .unwrap();
        assert_eq!(
            out.model_view,
            format!("Read image \"no-extension\" [{mime}] ({} bytes)", buf.len())
        );
        let first = read
            .execute(
                json!({"path":"no-extension", "offset":1, "limit":1}),
                ctx(cwd),
            )
            .await
            .unwrap();
        assert_eq!(first.images, out.images);
        assert_eq!(out.images[0].media_type, mime);
        assert_eq!(STANDARD.decode(&out.images[0].data_b64).unwrap(), buf);
    }
    let mut apng = png;
    apng.splice(
        33..33,
        b"\x00\x00\x00\x08acTL\x00\x00\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00"
            .iter()
            .copied(),
    );
    for buf in [
        apng,
        b"RIFF\x04\x00\x00\x00WEBP".to_vec(),
        b"\xff\xd8\xff\xd9".to_vec(),
        b"\x89PNG\r\n\x1a\n\0\0\0\0IEND\0\0\0\0".to_vec(),
        b"GIF89a\0\0\0\0\0\0\0;".to_vec(),
        b"\xff\xd8\xff\xf7\x00\x02\xff\xd9".to_vec(),
        b"row\nx\0".to_vec(),
        b"row\n\xf0\x9f".to_vec(),
    ] {
        fs::write(cwd.join("binary"), &buf).unwrap();
        let err = read
            .execute(json!({"path":"binary","limit":1}), ctx(cwd))
            .await
            .unwrap_err();
        assert!(err.to_string().contains(&format!(
            "File appears to be binary ({} bytes), not UTF-8 text",
            buf.len()
        )));
    }
    let mut src = "x".repeat(65535);
    src.push_str("🦀\nnext\n");
    fs::write(cwd.join("crossing"), src).unwrap();
    let out = read
        .execute(json!({"path":"crossing","offset":2}), ctx(cwd))
        .await
        .unwrap();
    assert!(out.model_view.ends_with("\nnext\n"));
    let zero_byte = read
        .execute(
            json!({"path":"crossing","offset":2,"limit":1,"byte_offset":0}),
            ctx(cwd),
        )
        .await
        .unwrap();
    assert!(zero_byte.model_view.ends_with("\nnext\n"));
}
