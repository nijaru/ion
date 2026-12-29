use super::loopback::request;
use super::*;

pub(super) fn repo(dir: &Path) -> PathBuf {
    let repo = dir.join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join("canary.txt"), "keep").unwrap();
    git(&repo, ["init", "-q"]);
    fs::write(repo.join("seed.txt"), "seed").unwrap();
    fs::create_dir_all(repo.join("packages/foo")).unwrap();
    fs::write(repo.join("packages/foo/AGENTS.md"), "package instructions").unwrap();
    git(&repo, ["add", "."]);
    git(
        &repo,
        [
            "-c",
            "user.name=ion",
            "-c",
            "user.email=ion@local",
            "commit",
            "-qm",
            "init",
        ],
    );
    repo
}

fn git(dir: &Path, args: impl IntoIterator<Item = impl AsRef<OsStr>>) {
    let out = std::process::Command::new("git")
        // Fixture commits must never invoke a contributor's signer or hooks.
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            dir.join(".git/ion-empty-global-config"),
        )
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn tool_reply(tool: &str, arguments: Value) -> Vec<Value> {
    vec![
        json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"id":"call_1","function":{"name":tool,"arguments":arguments.to_string()}}
        ]}}]}),
        json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
    ]
}

fn final_reply(text: &str) -> Vec<Value> {
    vec![
        json!({"choices":[{"index":0,"delta":{"content":text}}]}),
        json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
    ]
}

fn worktrees(dir: PathBuf) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

#[tokio::test]
async fn worktree_binds_tools_and_preserves_clean_tree() {
    let sock = loopback::listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let repo = repo(cli.path());
    let server = tokio::spawn(async move {
        let first = request(&sock, &tool_reply("bash", json!({"command":"pwd"}))).await;
        let second = request(&sock, &final_reply("done")).await;
        (first, second)
    });
    let args = [
        "--worktree",
        "--cwd",
        "repo",
        "--session",
        "new.db",
        "-p",
        "go",
    ];
    let out = success(cli.run(&args).await);
    assert_eq!(out.trim(), "done");
    let (first, second) = timeout(WAIT, server).await.unwrap().unwrap();
    assert_eq!(first["messages"][1]["content"], "go");
    let msg = second["messages"].as_array().unwrap().last().unwrap();
    let text = msg["content"].as_str().unwrap();
    assert!(text.contains("worktrees"), "{text}");
    assert!(!text.contains("repo"), "{text}");
    let reopen = cli.run(&args).await;
    assert!(!reopen.status.success());
    assert!(String::from_utf8_lossy(&reopen.stderr).contains("--worktree requires a new session"));
    assert_eq!(fs::read_to_string(repo.join("canary.txt")).unwrap(), "keep");
    assert_eq!(worktrees(cli.home().join("worktrees")).len(), 1);
}

#[tokio::test]
async fn worktree_preserves_tracked_package_and_falls_back_for_untracked_dir() {
    for (cwd, expected) in [
        ("repo/packages/foo", "packages/foo"),
        ("repo/untracked", ""),
    ] {
        let sock = loopback::listen().await;
        let cli = Cli::new();
        let repo = repo(cli.path());
        fs::create_dir(repo.join("untracked")).unwrap();
        cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
            .await;
        let server = tokio::spawn(async move {
            let first = request(
                &sock,
                &tool_reply("write", json!({"path":"marker","content":"ok"})),
            )
            .await;
            request(&sock, &final_reply("done")).await;
            first
        });
        let out = cli.run(&["--worktree", "--cwd", cwd, "-p", "go"]).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            stderr.contains("using worktree root"),
            expected.is_empty(),
            "{stderr}"
        );
        if expected.is_empty() {
            assert!(stderr.contains("untracked"), "{stderr}");
        }
        success(out);
        let first = timeout(WAIT, server).await.unwrap().unwrap();
        assert_eq!(
            first.to_string().contains("package instructions"),
            !expected.is_empty()
        );
        let trees = worktrees(cli.home().join("worktrees"));
        assert!(trees[0].join(expected).join("marker").is_file());
    }
}

#[tokio::test]
async fn dirty_worktree_is_kept_and_reported() {
    let sock = loopback::listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let repo = repo(cli.path());
    let server = tokio::spawn(async move {
        let first = request(
            &sock,
            &tool_reply("write", json!({"path":"scratch.txt","content":"user work"})),
        )
        .await;
        let second = request(&sock, &final_reply("done")).await;
        (first, second)
    });
    let out = cli
        .run(&[
            "--worktree",
            "--worktree-dir",
            "managed",
            "--cwd",
            "repo",
            "-p",
            "go",
        ])
        .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    timeout(WAIT, server).await.unwrap().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("worktree kept"), "{stderr}");
    let left = worktrees(cli.path().join("managed"));
    assert_eq!(left.len(), 1);
    assert!(!repo.join("managed").exists());
    assert_eq!(
        fs::read_to_string(left[0].join("scratch.txt")).unwrap(),
        "user work"
    );
    assert_eq!(fs::read_to_string(repo.join("canary.txt")).unwrap(), "keep");
}

#[tokio::test]
async fn worktree_config_enables_isolation_without_flag() {
    let sock = loopback::listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let repo = repo(cli.path());
    let cfg: Value = decode(&fs::read_to_string(cli.home().join("config.json")).unwrap());
    let cfg = json!({
        "default_model": cfg["default_model"],
        "providers": cfg["providers"],
        "worktree": {"enabled": true},
    });
    fs::write(
        cli.home().join("config.json"),
        serde_json::to_vec_pretty(&cfg).unwrap(),
    )
    .unwrap();
    let server = tokio::spawn(async move {
        let first = request(&sock, &tool_reply("bash", json!({"command":"pwd"}))).await;
        let second = request(&sock, &final_reply("done")).await;
        (first, second)
    });
    let acp = cli.run(&["acp"]).await;
    assert!(!acp.status.success());
    assert!(String::from_utf8_lossy(&acp.stderr).contains("worktree.enabled"));
    let out = success(cli.run(&["--cwd", "repo", "-p", "go"]).await);
    assert_eq!(out.trim(), "done");
    let (_, second) = timeout(WAIT, server).await.unwrap().unwrap();
    let msg = second["messages"].as_array().unwrap().last().unwrap();
    assert!(
        msg["content"].as_str().unwrap().contains("worktrees"),
        "{msg:?}"
    );
    assert_eq!(fs::read_to_string(repo.join("canary.txt")).unwrap(), "keep");
    assert_eq!(worktrees(cli.home().join("worktrees")).len(), 1);
}

#[tokio::test]
async fn worktree_saved_default_can_be_disabled_for_one_launch() {
    let sock = loopback::listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let repo = repo(cli.path());
    let cfg: Value = decode(&fs::read_to_string(cli.home().join("config.json")).unwrap());
    let cfg = json!({
        "default_model": cfg["default_model"],
        "providers": cfg["providers"],
        "worktree": {"enabled": true},
    });
    fs::write(
        cli.home().join("config.json"),
        serde_json::to_vec_pretty(&cfg).unwrap(),
    )
    .unwrap();
    success(cli.run(&["--no-worktree", "acp"]).await);
    assert!(!cli.home().join("worktrees").exists());

    let server = tokio::spawn(async move {
        let first = request(&sock, &tool_reply("bash", json!({"command":"pwd"}))).await;
        let second = request(&sock, &final_reply("done")).await;
        (first, second)
    });
    let out = success(
        cli.run(&["--no-worktree", "--cwd", "repo", "-p", "go"])
            .await,
    );
    assert_eq!(out.trim(), "done");
    let (_, second) = timeout(WAIT, server).await.unwrap().unwrap();
    let msg = second["messages"].as_array().unwrap().last().unwrap();
    let pwd = msg["content"].as_str().unwrap();
    assert!(!pwd.contains("worktrees"), "{pwd}");
    assert_eq!(fs::read_to_string(repo.join("canary.txt")).unwrap(), "keep");
    assert!(!cli.home().join("worktrees").exists());
    let saved: Value = decode(&fs::read_to_string(cli.home().join("config.json")).unwrap());
    assert_eq!(saved["worktree"], cfg["worktree"]);
}

#[tokio::test]
async fn worktree_flags_rejected_for_local_commands_and_reopen() {
    let cli = Cli::new();
    for args in [
        &["config", "--worktree"][..],
        &["config", "--no-worktree"],
        &["--no-worktree", "config"],
        &["models", "--worktree-dir", "x"],
        &["--resume", "--worktree"],
        &["--resume", "--no-worktree", "--worktree"],
        &["-c", "--worktree", "-p", "go"],
        &["--recover-turn", "--worktree", "-p", "go"],
        &["acp", "connect", "--worktree", "peer"],
        &["acp", "connect", "--no-worktree", "peer"],
        &["acp", "--worktree"],
        &["--worktree", "acp"],
    ] {
        let out = cli.run(args).await;
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
    assert!(!cli.home().join("worktrees").exists());
}
