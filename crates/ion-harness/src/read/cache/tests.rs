#![allow(clippy::unwrap_used)]

use std::fs::{self, FileTimes, OpenOptions};

use ion_agent::{CancellationToken, Tool, ToolContext};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::ReadTool;

#[tokio::test]
async fn paged_reread_after_a_rejected_edit_refreshes_the_digest_even_with_same_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let ctx = ToolContext::new(dir.path().into(), CancellationToken::new(), 4096);
    let reader = ReadTool::default();
    let editor = crate::EditTool::default();
    let page = json!({"path":"file","limit":1});
    let edit = |digest: &str| {
        json!({"path":"file","base_digest":digest,
        "edits":[{"old_text":"bravo","new_text":"fixed"}]})
    };
    fs::write(&path, "alpha\n").unwrap();
    let stamp = path.metadata().unwrap().modified().unwrap();
    let first = reader.execute(page.clone(), ctx.clone()).await.unwrap();
    let old = format!("{:x}", Sha256::digest(b"alpha\n"));
    assert!(first.model_view.contains(&old));

    let replacement = dir.path().join("replacement");
    fs::write(&replacement, "bravo\n").unwrap();
    OpenOptions::new()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_times(FileTimes::new().set_modified(stamp))
        .unwrap();
    fs::rename(replacement, &path).unwrap();
    assert_eq!(path.metadata().unwrap().modified().unwrap(), stamp);
    let err = editor.execute(edit(&old), ctx.clone()).await.unwrap_err();
    assert!(err.to_string().contains("base digest mismatch"));
    let second = reader.execute(page, ctx.clone()).await.unwrap();
    let fresh = format!("{:x}", Sha256::digest(b"bravo\n"));
    assert!(second.model_view.contains("bravo"));
    assert!(second.model_view.contains(&fresh), "{}", second.model_view);
    editor.execute(edit(&fresh), ctx).await.unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "fixed\n");
}

#[cfg(unix)]
#[tokio::test]
async fn pages_reuse_verified_digest_and_cache_evicts() {
    use super::{ENTRIES, FileStamp};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pages");
    let ctx = ToolContext::new(dir.path().into(), CancellationToken::new(), 4096);
    let tool = ReadTool::default();
    let src = "first\nsecond\nthird\n".repeat(20_000);
    fs::write(&path, &src).unwrap();
    let opened = fs::metadata(&path).unwrap();
    let stamp = FileStamp::new(&opened).unwrap();
    let hash = Sha256::digest(&src);
    for (offset, line) in [
        (1, "first"),
        (2, "second"),
        (3, "third"),
        (59_999, "second"),
    ] {
        let out = tool
            .execute(
                json!({"path":"pages","offset":offset,"limit":1}),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            out.model_view,
            format!(
                "sha256={hash:x} lines {offset}-{offset} of 60000 next_line={}\n{line}\n",
                offset + 1
            )
        );
        let stats = tool.cache.get(stamp).unwrap();
        assert_eq!(stats.digest[..], hash[..]);
        assert_eq!(stats.lines, 60_000);
    }

    let src = src.replacen("first", "newer", 1);
    fs::write(&path, &src).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(
            FileTimes::new()
                .set_modified(opened.modified().unwrap() + std::time::Duration::from_secs(1)),
        )
        .unwrap();
    let out = tool
        .execute(
            json!({"path":"pages","byte_offset":0,"limit":1}),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        out.model_view,
        format!(
            "sha256={:x} lines 1-1 of 60000 next_line=2\nnewer\n",
            Sha256::digest(&src)
        )
    );

    for i in 0..ENTRIES + 1 {
        let name = format!("file{i}");
        fs::write(dir.path().join(&name), name.as_bytes()).unwrap();
        tool.execute(json!({"path":name,"limit":1}), ctx.clone())
            .await
            .unwrap();
    }
    assert_eq!(tool.cache.0.lock().unwrap().len(), ENTRIES);
    assert_eq!(tool.cache.get(stamp), None);
}

#[tokio::test]
async fn cached_pages_handle_chunk_boundaries_and_distant_byte_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let src = "row\n".repeat(65_536);
    fs::write(dir.path().join("pages"), &src).unwrap();
    let ctx = ToolContext::new(dir.path().into(), CancellationToken::new(), 4096);
    let tool = ReadTool::default();
    let digest = Sha256::digest(&src);
    for args in [
        json!({"path":"pages","offset":16384,"limit":1}),
        json!({"path":"pages","offset":16384,"limit":1}),
        json!({"path":"pages","byte_offset":65532,"limit":1}),
    ] {
        let out = tool.execute(args, ctx.clone()).await.unwrap();
        assert_eq!(
            out.model_view,
            format!("sha256={digest:x} lines 16384-16384 of 65536 next_line=16385\nrow\n")
        );
    }
    for args in [
        json!({"path":"pages","offset":1,"byte_offset":200000,"limit":1}),
        json!({"path":"pages","offset":50001,"limit":1}),
    ] {
        let out = tool.execute(args, ctx.clone()).await.unwrap();
        assert_eq!(
            out.model_view,
            format!("sha256={digest:x} lines 50001-50001 of 65536 next_line=50002\nrow\n")
        );
    }

    // Several checkpoints share a line, including ones inside a UTF-8 character.
    let long = format!("a{}tail\nlast", "🦀".repeat(50_000));
    fs::write(dir.path().join("pages"), &long).unwrap();
    for args in [
        json!({"path":"pages","offset":2}),
        json!({"path":"pages","offset":1}),
        json!({"path":"pages","byte_offset":196609}),
    ] {
        let cold = ReadTool::default()
            .execute(args.clone(), ctx.clone())
            .await
            .unwrap();
        let warm = tool.execute(args, ctx.clone()).await.unwrap();
        assert_eq!(warm.model_view, cold.model_view);
        assert_eq!(warm.truncated, cold.truncated);
    }
}
