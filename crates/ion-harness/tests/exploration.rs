#![allow(clippy::unwrap_used)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use ion_agent::{CancellationToken, Tool, ToolContext};
use ion_harness::{
    ChildEnv, FindTool, GrepTool, LsTool, ToolSelection, base_tools_with_env,
    config::{CompactionSettings, Config},
    instructions,
    prompt::{SystemPromptOptions, build_system_prompt},
    read_only_tools, select_tools,
    skills::{self, SkillOptions},
};
use ion_session::ReplayPolicy;
use serde_json::json;

fn ctx(cwd: &Path, cap: usize) -> ToolContext {
    ToolContext::new(cwd.to_owned(), CancellationToken::new(), cap)
}

#[cfg(unix)]
#[tokio::test]
async fn only_matching_broken_links_invalidate_search_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for name in ["b.rs", "c.rs"] {
        fs::write(cwd.join(name), "needle").unwrap();
    }
    for (tool, mut args) in [
        (
            &FindTool::default() as &dyn Tool,
            json!({"pattern":"*.rs","limit":1}),
        ),
        (
            &GrepTool::default(),
            json!({"pattern":"needle","glob":"*.rs","limit":1}),
        ),
    ] {
        std::os::unix::fs::symlink("missing", cwd.join("a-link")).unwrap();
        let out = tool.execute(args.clone(), ctx(cwd, 1024)).await.unwrap();
        assert!(out.evidence.is_empty());
        assert!(
            out.model_view.contains("next_offset=1"),
            "{}",
            out.model_view
        );
        args["offset"] = json!(1);
        let out = tool.execute(args.clone(), ctx(cwd, 1024)).await.unwrap();
        assert!(out.model_view.starts_with("c.rs") && !out.truncated);

        fs::rename(cwd.join("a-link"), cwd.join("a.rs")).unwrap();
        args["offset"] = json!(0);
        let out = tool.execute(args, ctx(cwd, 1024)).await.unwrap();
        fs::remove_file(cwd.join("a.rs")).unwrap();
        assert!(out.evidence.search_incomplete());
        assert!(out.model_view.contains("Search incomplete"));
        assert!(!out.model_view.contains("next_offset"));
    }
}

#[tokio::test]
async fn large_ignore_rules_apply_or_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir_all(cwd.join("src/generated")).unwrap();
    fs::write(cwd.join("src/generated/hidden.rs"), "needle").unwrap();
    fs::write(cwd.join("src/visible.rs"), "needle").unwrap();
    let rules = cwd.join(".gitignore");
    for (tool, args) in [
        (
            &FindTool::default() as &dyn Tool,
            json!({"pattern":"*.rs","path":"src"}),
        ),
        (
            &GrepTool::default(),
            json!({"pattern":"needle","glob":"*.rs","path":"src"}),
        ),
    ] {
        fs::write(&rules, format!("{}generated/\n", "# empty\n".repeat(33000))).unwrap();
        let out = tool.execute(args.clone(), ctx(cwd, 1024)).await.unwrap();
        assert!(
            out.model_view.starts_with("visible.rs"),
            "{}",
            out.model_view
        );
        assert!(!out.model_view.contains("hidden") && !out.truncated);
        fs::write(&rules, vec![b'#'; 1024 * 1024 + 1]).unwrap();
        let err = tool.execute(args, ctx(cwd, 1024)).await.unwrap_err();
        assert!(err.to_string().contains(".gitignore"), "{err}");
        let files = ion_harness::workspace_files(cwd, "src/", &CancellationToken::new());
        assert!(files.limited && files.paths.is_empty());
    }
}

#[tokio::test]
async fn search_resets_repo_rules_and_scans_non_utf8_lines() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir_all(cwd.join(".git/info")).unwrap();
    fs::create_dir_all(cwd.join("nested/.git")).unwrap();
    fs::write(cwd.join(".git/info/exclude"), "a.txt").unwrap();
    fs::write(cwd.join(".ignore"), "b.txt").unwrap();
    fs::write(cwd.join(".gitignore"), "c.txt").unwrap();
    for name in ["a.txt", "b.txt", "nested/c.txt", "c.txt"] {
        fs::write(cwd.join(name), b"bad\xff\nneedle").unwrap();
    }
    let out = GrepTool::default()
        .execute(json!({"pattern":"needle", "glob":"*.txt"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "nested/c.txt:2:needle");
    let out = FindTool::default()
        .execute(json!({"pattern":"*.txt"}), ctx(cwd, 10))
        .await
        .unwrap();
    assert_eq!(out.model_view, "[bytes]");
}

#[tokio::test]
async fn linked_worktree_uses_shared_excludes_relative_to_the_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("checkout");
    let admin = dir.path().join("common/worktrees/test");
    fs::create_dir_all(&admin).unwrap();
    fs::create_dir_all(dir.path().join("common/info")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join(".git"), "gitdir: ../common/worktrees/test\n").unwrap();
    fs::write(admin.join("commondir"), "../..\n").unwrap();
    fs::write(dir.path().join("common/info/exclude"), "/src/*.txt\n").unwrap();
    fs::write(root.join(".gitignore"), "!src/keep.txt\n").unwrap();
    for name in ["src/local.txt", "src/keep.txt", "other.txt"] {
        fs::write(root.join(name), "needle").unwrap();
    }
    let out = FindTool::default()
        .execute(json!({"pattern":"*.txt"}), ctx(&root, 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "other.txt\nsrc/keep.txt");
    let out = GrepTool::default()
        .execute(json!({"pattern":"needle"}), ctx(&root.join("src"), 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "keep.txt:1:needle");
}

#[tokio::test]
async fn narrowing_search_keeps_workspace_rules_without_a_repository() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("work");
    fs::create_dir_all(cwd.join("src")).unwrap();
    fs::write(dir.path().join(".ignore"), "keep.txt\n").unwrap();
    fs::write(cwd.join(".ignore"), "/src/local.txt\n").unwrap();
    fs::write(cwd.join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(cwd.join("src/.gitignore"), "!keep.tmp\n").unwrap();
    for file in ["keep.txt", "keep.tmp", "local.txt", "drop.tmp"] {
        fs::write(cwd.join("src").join(file), "needle").unwrap();
    }
    for (path, prefix) in [(".", "src/"), ("src", "")] {
        let out = FindTool::default()
            .execute(json!({"path":path,"pattern":"*.txt"}), ctx(&cwd, 1024))
            .await
            .unwrap();
        assert_eq!(out.model_view, format!("{prefix}keep.txt"));
        let out = GrepTool::default()
            .execute(json!({"path":path,"pattern":"needle"}), ctx(&cwd, 1024))
            .await
            .unwrap();
        assert_eq!(
            out.model_view,
            format!("{prefix}keep.tmp:1:needle\n{prefix}keep.txt:1:needle")
        );
    }
}

#[tokio::test]
async fn discovery_uses_repository_rules_not_directory_names() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir(cwd.join("config")).unwrap();
    for name in ["node_modules", "target"] {
        fs::create_dir(cwd.join(name)).unwrap();
        fs::write(cwd.join(name).join("generated"), "needle").unwrap();
        fs::write(cwd.join("config").join(name), "needle").unwrap();
    }
    fs::write(cwd.join(".git"), "gitdir: needle\n").unwrap();
    let find = FindTool::default();
    let out = find
        .execute(json!({"pattern":"generated"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "node_modules/generated\ntarget/generated");
    fs::write(cwd.join(".gitignore"), "target/\nnode_modules/\n").unwrap();
    let out = find
        .execute(
            json!({"pattern":"generated", "path":"target/"}),
            ctx(cwd, 1024),
        )
        .await
        .unwrap();
    assert_eq!(out.model_view, "generated");
    let scoped = GrepTool::default()
        .execute(
            json!({"pattern":"needle", "path":"node_modules"}),
            ctx(cwd, 1024),
        )
        .await
        .unwrap();
    assert_eq!(scoped.model_view, "generated:1:needle");
    let out = GrepTool::default()
        .execute(json!({"pattern":"needle"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert_eq!(
        out.model_view,
        "config/node_modules:1:needle\nconfig/target:1:needle"
    );
}

#[tokio::test]
async fn exploration_tools_search_and_bound_output() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for d in ["src/nested", "target", "node_modules", ".git", "empty"] {
        fs::create_dir_all(cwd.join(d)).unwrap();
    }
    for (file, text) in [
        (
            ".gitignore",
            "*.log\n!keep.log\n/src/skip.rs\ntarget/\nnode_modules/\n",
        ),
        ("src/main.rs", "first\nmatch.\nnext\nmatch!\nlast\n"),
        ("src/nested/.gitignore", "skip.rs\n"),
        ("src/nested/skip.rs", "match.\n"),
        ("src/skip.rs", "match.\n"),
        ("src/keep.log", "MATCH.\n"),
        ("src/drop.log", "match.\n"),
        ("target/drop.rs", "match.\n"),
        ("node_modules/drop.rs", "match.\n"),
        (".git/drop.rs", "match.\n"),
        ("src/bin.rs", "match.\n\0"),
        ("src/B.txt", ""),
        (".dotfile", "meta"),
    ] {
        fs::write(cwd.join(file), text).unwrap();
    }
    fs::write(
        cwd.join("src/min.rs"),
        format!("needle {}", "é".repeat(1000)),
    )
    .unwrap();
    let grep = GrepTool::default();
    let out = grep
        .execute(
            json!({
                "pattern":"MATCH.", "literal":true, "ignore_case":true, "context":1,
            }),
            ctx(cwd, 50 * 1024),
        )
        .await
        .unwrap();
    assert_eq!(
        out.model_view,
        "[Skipped 1 binary file]\nsrc/keep.log:1:MATCH.\nsrc/main.rs-1-first\nsrc/main.rs:2:match.\nsrc/main.rs-3-next"
    );
    let out = grep
        .execute(
            json!({"path":"src","pattern":"^match[.!]","glob":"**/*.rs","limit":1}),
            ctx(cwd, 1024),
        )
        .await
        .unwrap();
    assert_eq!(
        out.model_view,
        "[Skipped 1 binary file]\nmain.rs:2:match.\n[Results truncated: match limit; next_offset=1]"
    );
    let out = grep
        .execute(json!({"pattern":"needle","glob":"*.rs"}), ctx(cwd, 4096))
        .await
        .unwrap();
    assert_eq!(
        out.model_view.split_once(":1:").unwrap().1.chars().count(),
        500
    );
    assert!(out.truncated);
    assert!(out.model_view.ends_with('…'));
    let out = grep
        .execute(json!({"pattern":"needle"}), ctx(cwd, 128))
        .await
        .unwrap();
    assert!(out.model_view.len() <= 128);
    assert!(out.model_view.contains("needle"), "{}", out.model_view);
    assert!(
        grep.execute(json!({"pattern":"["}), ctx(cwd, 1024))
            .await
            .is_err()
    );

    let find = FindTool::default();
    let out = find
        .execute(
            json!({"pattern":"src/**/*.{rs,txt}","limit":2}),
            ctx(cwd, 1024),
        )
        .await
        .unwrap();
    assert_eq!(
        out.model_view,
        "src/B.txt\nsrc/bin.rs\n[Results truncated: result limit; next_offset=2]"
    );
    assert!(out.truncated);
    let out = find
        .execute(json!({"pattern":"src/[mb]*.rs"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "src/bin.rs\nsrc/main.rs\nsrc/min.rs");

    let ls = LsTool::default();
    let out = ls.execute(json!({}), ctx(cwd, 1024)).await.unwrap();
    assert_eq!(
        out.model_view,
        ".dotfile\n.git/\n.gitignore\nempty/\nnode_modules/\nsrc/\ntarget/"
    );
    let out = ls
        .execute(json!({"path":"empty"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "(empty directory)");
    for tool in [&grep as &dyn Tool, &find, &ls] {
        assert_eq!(tool.replay(), ReplayPolicy::Idempotent);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ls_keeps_dangling_links_and_marks_directory_targets() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    symlink("missing", cwd.join("broken")).unwrap();
    let ls = LsTool::default();
    let out = ls.execute(json!({}), ctx(cwd, 1024)).await.unwrap();
    assert_eq!(out.model_view, "broken");
    symlink(".", cwd.join("here")).unwrap();
    let out = ls.execute(json!({}), ctx(cwd, 1024)).await.unwrap();
    assert_eq!(out.model_view, "broken\nhere/");
    let out = ls
        .execute(json!({"limit":1}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert!(out.truncated && out.model_view.starts_with("broken\n"));
}

#[tokio::test]
async fn exploration_tools_disclose_only_substituted_paths_within_the_budget() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let actual = cwd.join("author’s notes");
    fs::create_dir(&actual).unwrap();
    fs::write(actual.join("main.rs"), "needle").unwrap();
    let note = format!("Matched path: {}\n", json!(actual));
    for (tool, pattern, expected) in [
        (&LsTool::default() as &dyn Tool, None, "main.rs"),
        (&FindTool::default(), Some("*.rs"), "main.rs"),
        (&GrepTool::default(), Some("needle"), "main.rs:1:needle"),
    ] {
        let mut args = json!({"path":"author's\u{a0}notes"});
        if let Some(pattern) = pattern {
            args["pattern"] = json!(pattern);
        }
        let out = tool.execute(args.clone(), ctx(cwd, 1024)).await.unwrap();
        assert_eq!(out.model_view, format!("{note}{expected}"));
        assert_eq!(out.evidence.read_paths(&[]), [actual.to_str().unwrap()]);
        assert_eq!(tool.facts(&json!({})), tool.facts(&json!({"path":"."})));
        let cap = note.len() + 5;
        let out = tool.execute(args.clone(), ctx(cwd, cap)).await.unwrap();
        assert!(out.model_view.starts_with(&note) && out.model_view.len() <= cap);
        args["path"] = json!("author’s notes");
        let out = tool.execute(args, ctx(cwd, 1024)).await.unwrap();
        assert_eq!(out.model_view, expected);
        assert!(out.evidence.is_empty());
    }
}

#[tokio::test]
async fn spelling_substitution_preserves_incomplete_search_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let actual = cwd.join("don’t");
    fs::create_dir_all(actual.join("blocked/.ignore")).unwrap();
    let out = FindTool::default()
        .execute(json!({"path":"don't","pattern":"*.rs"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert!(out.evidence.search_incomplete());
    assert_eq!(out.evidence.read_paths(&[]), [actual.to_str().unwrap()]);
}

#[tokio::test]
async fn exploration_tools_accept_encoded_directory_urls() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let src = cwd.join("source files");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("main.rs"), "needle").unwrap();
    let url = url::Url::from_directory_path(&src).unwrap();
    let path = url.as_str();
    for (tool, args, expected) in [
        (
            &LsTool::default() as &dyn Tool,
            json!({"path":path}),
            "main.rs",
        ),
        (
            &FindTool::default(),
            json!({"path":path,"pattern":"*.rs"}),
            "main.rs",
        ),
        (
            &GrepTool::default(),
            json!({"path":path,"pattern":"needle"}),
            "main.rs:1:needle",
        ),
    ] {
        let out = tool.execute(args, ctx(cwd, 1024)).await.unwrap();
        assert_eq!(out.model_view, expected);
    }
}

#[tokio::test]
async fn gitignore_uses_git_bytes_and_literal_braces_not_find_globs() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join(".gitignore"),
        "\u{feff}hidden.txt\nkeep.txt\\ \nna?ve.txt\n{foo,bar}.txt\n",
    )
    .unwrap();
    for name in [
        "hidden.txt",
        "keep.txt",
        "naive.txt",
        "naïve.txt",
        "{foo,bar}.txt",
        "foo.txt",
        "bar.txt",
    ] {
        fs::write(cwd.join(name), "").unwrap();
    }
    for (pattern, expected) in [
        ("*.txt", "bar.txt\nfoo.txt\nkeep.txt\nnaïve.txt"),
        ("{foo,bar}.txt", "bar.txt\nfoo.txt"),
    ] {
        let out = FindTool::default()
            .execute(json!({"pattern":pattern}), ctx(cwd, 1024))
            .await
            .unwrap();
        assert_eq!(out.model_view, expected);
    }
}

#[tokio::test]
async fn gitignore_embedded_stars_stay_in_one_component() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir_all(cwd.join("src/a/nested")).unwrap();
    fs::write(cwd.join(".gitignore"), "src/a**b.txt\nsrc/**/hidden.txt\n").unwrap();
    for path in [
        "src/axb.txt",
        "src/a/nested/b.txt",
        "src/a/nested/hidden.txt",
    ] {
        fs::write(cwd.join(path), "").unwrap();
    }
    let out = FindTool::default()
        .execute(json!({"pattern":"*.txt"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "src/a/nested/b.txt");
}

#[tokio::test]
async fn search_pages_count_results_not_context_and_resume_after_byte_clipping() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for i in 0..15 {
        fs::write(cwd.join(format!("file{i:02}.rs")), "hit hit\nmiddle\nhit\n").unwrap();
    }
    fs::write(cwd.join("binary.rs"), "hit\n\0").unwrap();
    let grep = GrepTool::default();
    let out = grep
        .execute(
            json!({"pattern":"hit","offset":1,"limit":1,"context":2}),
            ctx(cwd, 512),
        )
        .await
        .unwrap();
    assert_eq!(
        out.model_view,
        "[Skipped 1 binary file]\nfile00.rs-1-hit hit\nfile00.rs-2-middle\nfile00.rs:3:hit\n[Results truncated: match limit; next_offset=2]"
    );
    let out = grep
        .execute(
            json!({"pattern":"hit","mode":"count","offset":13,"limit":2,"context":2}),
            ctx(cwd, 512),
        )
        .await
        .unwrap();
    assert_eq!(
        out.model_view,
        "[Skipped 1 binary file]\nfile13.rs:2\nfile14.rs:2"
    );
    assert!(!out.truncated);
    for (tool, mut args) in [
        (&grep as &dyn Tool, json!({"pattern":"hit","mode":"files"})),
        (
            &FindTool::default() as &dyn Tool,
            json!({"pattern":"file*.rs"}),
        ),
    ] {
        let mut paths = Vec::new();
        for _ in 0..15 {
            let page = tool.execute(args.clone(), ctx(cwd, 96)).await.unwrap();
            assert!(page.model_view.len() <= 96);
            let mut lines = page.model_view.lines();
            if tool.spec().name == "grep" {
                assert_eq!(lines.next(), Some("[Skipped 1 binary file]"));
            }
            if page.truncated {
                let footer = lines.next_back().unwrap();
                let next: usize = footer
                    .split_once("next_offset=")
                    .unwrap()
                    .1
                    .trim_end_matches(']')
                    .parse()
                    .unwrap();
                assert!(next > paths.len());
                args["offset"] = json!(next);
            }
            paths.extend(lines.map(str::to_owned));
            if !page.truncated {
                break;
            }
            assert_eq!(args["offset"], paths.len());
        }
        assert_eq!(
            paths,
            (0..15)
                .map(|i| format!("file{i:02}.rs"))
                .collect::<Vec<_>>()
        );
    }
}

#[tokio::test]
async fn grep_does_not_hide_matches_that_fit_on_the_page() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("log"), "needle\n".repeat(9)).unwrap();
    let out = GrepTool::default()
        .execute(json!({"pattern":"needle"}), ctx(dir.path(), 120))
        .await
        .unwrap();
    assert_eq!(
        out.model_view.matches("needle").count(),
        9,
        "{}",
        out.model_view
    );
    assert!(!out.truncated);

    // With only room for the line number and an ellipsis, defer the hit.
    let out = GrepTool::default()
        .execute(json!({"pattern":"needle"}), ctx(dir.path(), 113))
        .await
        .unwrap();
    let (rows, note) = out.model_view.split_once("\n[Results truncated: ").unwrap();
    let count = rows.lines().count();
    assert_eq!(rows.matches("needle").count(), count);
    assert!(note.ends_with(&format!("next_offset={count}]")));
}

#[tokio::test]
async fn grep_prefers_the_complete_match_over_leading_context() {
    let dir = tempfile::tempdir().unwrap();
    for (count, tail) in [(498, "tail"), (499, "")] {
        let hit = format!("BEGIN{}END", "λ".repeat(count - 8));
        fs::write(
            dir.path().join("log"),
            format!("{}{hit}{tail}", "x".repeat(800)),
        )
        .unwrap();
        let out = GrepTool::default()
            .execute(json!({"pattern":"BEGIN.*END"}), ctx(dir.path(), 4096))
            .await
            .unwrap();
        let snippet = out.model_view.strip_prefix("log:1:").unwrap();
        assert!(snippet.contains(&hit), "{snippet}");
        assert!(snippet.chars().count() <= 500 && out.truncated);
    }
}

#[tokio::test]
async fn grep_keeps_the_hit_and_its_trailing_context_at_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let long = "é".repeat(40_000);
    fs::write(
        cwd.join("log"),
        format!("a\nhit one\nb\n{long}hit two\r\nhit three\nc\nhit four"),
    )
    .unwrap();
    let out = GrepTool::default()
        .execute(
            json!({"pattern":"hit","context":1,"limit":2}),
            ctx(cwd, 4096),
        )
        .await
        .unwrap();
    assert!(
        out.model_view
            .starts_with("log-1-a\nlog:2:hit one\nlog-3-b\nlog:4:…")
    );
    assert!(
        out.model_view
            .ends_with("hit two\nlog-5-hit three\n[Results truncated: match limit; next_offset=2]")
    );
    assert!(out.truncated);
    fs::write(cwd.join("log"), format!("hit two{long}\nhit three")).unwrap();
    let out = GrepTool::default()
        .execute(json!({"pattern":"hit","limit":1}), ctx(cwd, 128))
        .await
        .unwrap();
    assert!(out.model_view.contains("hit two"), "{}", out.model_view);
    assert!(out.truncated && out.model_view.len() <= 128);
}

#[tokio::test]
async fn find_uses_smart_case_and_grep_excludes_relative_globs() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for path in ["src/Main.rs", "pkg/src/other.rs"] {
        fs::create_dir_all(cwd.join(path).parent().unwrap()).unwrap();
        fs::write(cwd.join(path), "needle").unwrap();
    }
    let find = FindTool::default();
    for (pattern, expected) in [
        ("././src/main.rs", "src/Main.rs"),
        ("././main.rs", "src/Main.rs"),
        ("src/MAIN.rs", "(no files found)"),
        ("**/src/*.rs", "pkg/src/other.rs\nsrc/Main.rs"),
    ] {
        let out = find
            .execute(json!({"pattern":pattern}), ctx(cwd, 1024))
            .await
            .unwrap();
        assert_eq!(out.model_view, expected, "{pattern}");
    }
    let absolute = cwd.join("src/*.rs");
    let out = find
        .execute(json!({"pattern":absolute}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "src/Main.rs");
    let grep = GrepTool::default();
    for (glob, expected) in [
        ("!././src/**", "pkg/src/other.rs:1:needle"),
        ("././src/*.rs", "src/Main.rs:1:needle"),
        ("src/main.rs", "(no matches)"),
    ] {
        let out = grep
            .execute(json!({"pattern":"needle","glob":glob}), ctx(cwd, 1024))
            .await
            .unwrap();
        assert_eq!(out.model_view, expected, "{glob}");
    }
}

#[tokio::test]
async fn grep_reports_binary_files_even_when_nul_follows_an_early_match() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("late"),
        format!("needle\n{}\0", "x".repeat(65_536)),
    )
    .unwrap();
    fs::write(cwd.join("early"), "\0needle").unwrap();
    let grep = GrepTool::default();
    let out = grep
        .execute(json!({"pattern":"needle","path":"late"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert!(
        out.model_view.contains("Skipped") && out.model_view.contains("binary"),
        "{}",
        out.model_view
    );
    assert!(!out.model_view.contains("no matches") && !out.model_view.contains("needle"));
    fs::write(cwd.join("text"), "needle").unwrap();
    let out = grep
        .execute(json!({"pattern":"needle"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "[Skipped 2 binary files]\ntext:1:needle");

    // The skip notice and one long match leave room only for a short cursor.
    fs::write(
        cwd.join("text"),
        format!("needle{}\nneedle", "x".repeat(120)),
    )
    .unwrap();
    let out = grep
        .execute(json!({"pattern":"needle", "limit":1}), ctx(cwd, 128))
        .await
        .unwrap();
    assert!(out.truncated && out.model_view.len() <= 128);
    assert!(out.model_view.contains("text:1:needle"));
    assert!(
        out.model_view.contains("next_offset=1"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn grep_reports_files_it_could_not_scan() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::File::create(cwd.join("big"))
        .unwrap()
        .set_len(65 * 1024 * 1024)
        .unwrap();
    let grep = GrepTool::default();
    let err = grep
        .execute(json!({"pattern":"needle","path":"big"}), ctx(cwd, 1024))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("file exceeds"), "{err}");
    fs::write(cwd.join("ok"), "needle").unwrap();
    let out = grep
        .execute(json!({"pattern":"needle"}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert!(out.model_view.contains("ok:1:needle"));
    assert!(out.model_view.contains("could not scan 1 file"));
}

#[tokio::test]
async fn ls_sorts_names_before_adding_directory_markers() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir(cwd.join("src")).unwrap();
    fs::write(cwd.join("src.rs"), "").unwrap();
    let out = LsTool::default()
        .execute(json!({"limit":1}), ctx(cwd, 1024))
        .await
        .unwrap();
    assert_eq!(out.model_view, "src/\n[Results truncated: result limit]");
}

#[test]
fn only_file_exploration_shares_the_read_group() {
    let group = GrepTool::default().parallel_group().unwrap();
    assert_ne!(
        ion_harness::SubagentTool::new().parallel_group(),
        Some(group)
    );
    let tools = ion_harness::tools().into_iter().chain(read_only_tools());
    for tool in tools {
        let name = tool.spec().name;
        assert_eq!(
            tool.parallel_group() == Some(group),
            matches!(name.as_str(), "read" | "grep" | "find" | "ls"),
            "{name}"
        );
    }
}

#[test]
fn selection_preserves_default_and_read_only_authority() {
    let names = |tools: Vec<std::sync::Arc<dyn Tool>>| {
        tools
            .iter()
            .map(|tool| tool.spec().name)
            .collect::<Vec<_>>()
    };
    let code = cfg!(feature = "code-mode");
    assert_eq!(
        names(base_tools_with_env(ChildEnv::default())),
        ["read", "grep", "find", "write", "edit", "bash"]
    );
    let mut read_only_names = vec!["read", "grep", "find", "ls"];
    if code {
        read_only_names.push("codemode");
    }
    assert_eq!(names(read_only_tools()), read_only_names);
    let read_only_names = ["read", "grep", "find", "ls"];
    let select = |opts| select_tools(ChildEnv::default(), opts, Vec::new()).map(names);
    let default = vec!["read", "write", "edit", "bash", "web_fetch"];
    assert_eq!(select(ToolSelection::default()).unwrap(), default);
    for compact in [false, true] {
        let selected = select(ToolSelection {
            tools: Some("read,compact"),
            compact,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(selected.iter().any(|name| name == "compact"), compact);
    }
    assert_eq!(
        select(ToolSelection {
            access: ion_harness::Access::ReadOnly,
            ..ToolSelection::default()
        })
        .unwrap(),
        read_only_names
    );
    assert_eq!(
        select(ToolSelection {
            defaults: Some("read"),
            ..ToolSelection::default()
        })
        .unwrap(),
        ["read"]
    );
    assert_eq!(
        select(ToolSelection {
            tools: Some("ls, read,grep,ls"),
            ..ToolSelection::default()
        })
        .unwrap(),
        ["ls", "read", "grep"]
    );
    let mut config = Config {
        default_tools: vec!["subagent".into()],
        ..Default::default()
    };
    config.set_optional_tools(&["subagent"], false);
    let disabled = config.default_tools.join(",");
    assert!(
        select(ToolSelection {
            defaults: Some(&disabled),
            compact: true,
            ..Default::default()
        })
        .unwrap()
        .is_empty()
    );
    let delta = vec!["read", "write", "web_fetch", "grep"];
    assert_eq!(
        select(ToolSelection {
            tools: Some("+grep,-bash"),
            exclude_tools: Some("edit"),
            ..ToolSelection::default()
        })
        .unwrap(),
        delta
    );
    let excluded = vec!["read", "grep", "ls"];
    assert_eq!(
        select(ToolSelection {
            access: ion_harness::Access::ReadOnly,
            exclude_tools: Some("find"),
            ..ToolSelection::default()
        })
        .unwrap(),
        excluded
    );
    assert!(
        select(ToolSelection {
            access: ion_harness::Access::ReadOnly,
            tools: Some("+bash"),
            ..ToolSelection::default()
        })
        .is_err()
    );
    assert!(
        select(ToolSelection {
            no_tools: true,
            tools: Some("read"),
            ..ToolSelection::default()
        })
        .unwrap()
        .is_empty()
    );
    if code {
        assert_eq!(
            select(ToolSelection {
                access: ion_harness::Access::ReadOnly,
                tools: Some("codemode,codemode,read"),
                ..ToolSelection::default()
            })
            .unwrap(),
            ["codemode", "read"]
        );
        assert_eq!(
            select(ToolSelection {
                tools: Some("-codemode"),
                ..ToolSelection::default()
            })
            .unwrap(),
            default
        );
        assert_eq!(
            select(ToolSelection {
                access: ion_harness::Access::ReadOnly,
                exclude_tools: Some("codemode"),
                ..ToolSelection::default()
            })
            .unwrap(),
            ["read", "grep", "find", "ls"]
        );
        assert!(
            select(ToolSelection {
                access: ion_harness::Access::ReadOnly,
                tools: Some("codemode,bash"),
                ..ToolSelection::default()
            })
            .is_err()
        );
    }
}

#[test]
fn skill_discovery_and_system_prompt_use_progressive_disclosure() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let home = cwd.join("home");
    for folder in [
        "home/skills/global",
        ".ion/skills/local",
        ".agents/skills/manual",
        ".agents/skills/target/bad",
    ] {
        fs::create_dir_all(cwd.join(folder)).unwrap();
    }
    fs::write(
        home.join("skills/global/SKILL.md"),
        "---\nname: global\ndescription: >-\n  First part\n  second & more\n---\nprivate body",
    )
    .unwrap();
    fs::write(
        cwd.join(".ion/skills/local/SKILL.md"),
        "---\nname: 'a''b'\ndescription: \"Use <locally> # here\"\n---\nprivate body",
    )
    .unwrap();
    fs::write(cwd.join(".agents/skills/manual/SKILL.md"), "---\nname: manual\ndescription: hidden\ndisable-model-invocation: true # explicit only\n---\nprivate body").unwrap();
    fs::write(
        cwd.join(".agents/skills/target/bad/SKILL.md"),
        "---\nname: skipped\ndescription: hidden\n---\nprivate body",
    )
    .unwrap();
    fs::write(
        cwd.join("extra.md"),
        "\u{feff}---\r\nname: extra\r\ndescription: added\r\n---\r\nprivate body",
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(home.join("skills/global"), cwd.join(".agents/skills/alias"))
        .unwrap();
    let found = skills::discover(SkillOptions {
        cwd,
        ion_home: Some(&home),
        user_home: None,
        explicit: &[
            PathBuf::from("extra.md"),
            PathBuf::from(".ion/skills/local"),
        ],
    });
    assert!(found.warnings.is_empty(), "{:?}", found.warnings);
    let mut names: Vec<_> = found.skills.iter().map(|s| s.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["a'b", "extra", "global", "manual"]);

    fs::write(home.join("CLAUDE.MD"), "global rule").unwrap();
    fs::write(cwd.join("AGENTS.md"), "local rule").unwrap();
    let docs = instructions::discover_with_home(cwd, Some(cwd), Some(&home)).unwrap();
    let mut opts = SystemPromptOptions::new(cwd, &["read", "bash", "edit", "compact", "read"]);
    opts.instructions = &docs;
    opts.skills = &found.skills;
    opts.append_prompt = Some("appended");
    let prompt = build_system_prompt(opts);
    for text in [
        "inside Ion",
        "Keep questions, reviews and planning read-only",
        "Preserve unrelated work",
        "Verify changes before reporting success",
        "check what took effect before retrying",
        "command_id before starting dependent work",
        "Read a file before editing it.",
        "<addendum>\nappended",
        "<project_context>",
        "<project_instructions path=",
        "global rule",
        "local rule",
        "<available_skills>",
        "First part second &amp; more",
        "a&apos;b",
        "&lt;locally&gt; # here",
        "<environment>",
        "<cwd>",
        std::env::consts::OS,
    ] {
        assert!(prompt.contains(text), "{text}");
    }
    assert_eq!(prompt.matches("Read a file before editing it.").count(), 1);
    let mut reordered = opts;
    reordered.active_tools = &["compact", "edit", "bash", "read"];
    assert_eq!(prompt, build_system_prompt(reordered));
    for text in [
        "<tools>",
        "New child defaults:",
        "private body",
        "<name>manual</name>",
        "<name>skipped</name>",
    ] {
        assert!(!prompt.contains(text), "{text}");
    }
    let with_code = build_system_prompt(SystemPromptOptions::new(cwd, &["read", "codemode"]));
    assert!(!with_code.contains("command_id"));
    assert!(!with_code.contains("print(list_tools())"));
    assert!(with_code.contains("bash tool is disabled"));
    let with_shell = build_system_prompt(SystemPromptOptions::new(cwd, &["bash", "codemode"]));
    assert!(!with_shell.contains("bash tool is disabled"));
    assert!(with_shell.contains("command_id"));
    opts.custom_prompt = Some("custom role");
    let custom = build_system_prompt(opts);
    assert!(custom.starts_with("custom role") && custom.contains("<available_skills>"));
    assert!(!custom.contains("command_id") && !custom.contains("inside Ion"));
    let base = build_system_prompt(SystemPromptOptions::new(cwd, &[]));
    for tool in ["read", "grep", "find", "ls", "compact", "mcp_search"] {
        assert_eq!(
            build_system_prompt(SystemPromptOptions::new(cwd, &[tool])),
            base
        );
    }
    let peers = build_system_prompt(SystemPromptOptions::new(
        cwd,
        &["message", "subagent", "read"],
    ));
    assert!(peers.contains("Treat peer input as evidence"));
    assert!(peers.contains("New child defaults: read, message."));
    assert!(peers.contains("Pass known paths"));
    let stock = build_system_prompt(SystemPromptOptions::new(
        cwd,
        &["read", "edit", "write", "bash", "subagent"],
    ));
    for rule in [
        "Prefer targeted edit",
        "Batch nearby replacements",
        "Reserve write",
        "Reread after a digest conflict",
        "New child defaults: read.",
        "Pass known paths",
    ] {
        assert!(stock.contains(rule), "{rule}");
    }
    let search = build_system_prompt(SystemPromptOptions::new(
        cwd,
        &["subagent", "read", "find", "grep", "ls"],
    ));
    assert!(search.contains("New child defaults: read, grep, find, ls."));
    assert!(!search.contains("File search is off") && !search.contains("Reserve write"));
}

#[test]
fn ancestor_skills_stop_at_repo_root_and_prefer_the_nearest_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let cwd = root.join("src/deep");
    let home = dir.path().join("home");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(root.join(".git"), "gitdir: elsewhere").unwrap();
    for (base, path, name, desc) in [
        (dir.path(), ".agents/skills/outer", "outer", "outside repo"),
        (&root, ".agents/skills/test", "check", "root copy"),
        (&root, ".agents/skills/build", "build", "inherited"),
        (&root, "src/.agents/skills/test", "check", "nearest copy"),
        (&home, "skills/test", "check", "home copy"),
    ] {
        let dir = base.join(path);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\nRun checks."),
        )
        .unwrap();
    }
    let found = skills::discover(SkillOptions {
        cwd: &cwd,
        ion_home: Some(&home),
        user_home: None,
        explicit: &[],
    });
    assert!(found.warnings.is_empty());
    let skills: Vec<_> = found
        .skills
        .iter()
        .map(|s| (s.name.as_str(), s.description.as_str()))
        .collect();
    assert_eq!(skills, [("check", "nearest copy"), ("build", "inherited")]);
}

#[test]
fn shared_skills_keep_user_priority_when_home_is_a_workspace_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user");
    let ion = dir.path().join("ion");
    let cwd = user.join("work");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(dir.path().join(".git"), "gitdir: elsewhere").unwrap();
    for (path, desc) in [
        (ion.join("skills/check"), "Ion copy"),
        (user.join(".agents/skills/check"), "shared copy"),
        (user.join(".agents/skills/build"), "shared only"),
    ] {
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("SKILL.md"),
            format!("---\ndescription: {desc}\n---\nRun checks."),
        )
        .unwrap();
    }
    let found = skills::discover(SkillOptions {
        cwd: &cwd,
        ion_home: Some(&ion),
        user_home: Some(&user),
        explicit: &[],
    });
    assert!(found.warnings.is_empty());
    assert_eq!(
        found
            .skills
            .iter()
            .map(|s| s.description.as_str())
            .collect::<Vec<_>>(),
        ["Ion copy", "shared only"]
    );
}

#[test]
fn compaction_defaults_and_overrides_deserialize() {
    let cfg: Config = serde_json::from_value(json!({})).unwrap();
    assert_eq!(cfg.compaction, CompactionSettings::default());
    let cfg: Config = serde_json::from_value(
        json!({"compaction":{"hints":true,"context_window":64000,"model":"compact"}}),
    )
    .unwrap();
    assert!(cfg.compaction.enabled && cfg.compaction.hints);
    assert_eq!(cfg.compaction.reserve_tokens, 16384);
    assert_eq!(cfg.compaction.keep_recent_tokens, 20000);
    assert_eq!(cfg.compaction.context_window, Some(64000));
    assert_eq!(cfg.compaction.model.as_deref(), Some("compact"));
}
