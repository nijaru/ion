use super::*;

#[cfg(unix)]
#[tokio::test]
async fn acp_catalog_is_offline_until_refresh_and_keeps_last_good_choices() {
    use std::os::unix::fs::PermissionsExt;
    let cli = Cli::new();
    fs::create_dir(cli.home()).unwrap();
    let agy = cli.path().join("agy");
    fs::write(
        &agy,
        r#"#!/bin/sh
set -eu
[ "$1" = models ] && [ -z "${LAB_API_KEY+x}" ] || exit 1
echo models >> "$ION_HOME/agy.log"
printf 'gemini-4-neon-high\tGemini Neon (High)\ngemini-4-neon-low\tGemini Neon (Low)\n'
"#,
    )
    .unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o755)).unwrap();
    let script = r#"set -eu
[ -z "${LAB_API_KEY+x}" ] || exit 1
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$ION_HOME/peer.log"
    case "$line" in
        *initialize*) echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}';;
        *session/new*) echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","configOptions":[{"id":"engine","type":"select","category":"model","options":[{"value":"vendor/model-high","name":"Model"}]}]}}';;
        *) exit 1;;
    esac
done"#;
    let path = cli.home().join("config.json");
    let mut cfg = json!({"acp":[{"id":"peer","command":["/bin/sh","-c",script]}]});
    fs::write(&path, cfg.to_string()).unwrap();
    let models = |refresh| {
        let mut cmd = cli.cmd(["models", "--json"]);
        cmd.env("PATH", cli.path()).env("LAB_API_KEY", "dummy-key");
        if refresh {
            cmd.arg("--refresh-acp");
        }
        async move { decode(&success(run(&mut cmd).await)) }
    };
    assert_eq!(models(false).await["acp_providers"], json!(["peer"]));
    cfg["acp"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"antigravity"}));
    fs::write(&path, cfg.to_string()).unwrap();
    let before = models(false).await;
    assert_eq!(before["acp_providers"], json!(["peer", "antigravity"]));
    assert!(!cli.home().join("peer.log").exists());
    assert!(!cli.home().join("agy.log").exists());
    let listed = models(true).await;
    let acp: Vec<_> = listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["backend"] == "acp")
        .collect();
    assert_eq!(acp.len(), 2);
    assert_eq!(acp[0]["model"], "vendor/model-high");
    assert_eq!(acp[0]["model_option"], "engine");
    assert_eq!(acp[0]["enabled_efforts"], Value::Null);
    assert_eq!(acp[1]["model"], "gemini-4-neon");
    assert_eq!(acp[1]["enabled_efforts"], json!(["Low", "High"]));
    assert!(
        acp.iter()
            .all(|r| r.get("endpoint").is_none() && r.get("credential").is_none())
    );
    assert!(!listed.to_string().contains("peer.log"));
    assert_eq!(models(false).await, listed);
    assert_eq!(
        fs::read_to_string(cli.home().join("peer.log"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(
        fs::read_to_string(cli.home().join("agy.log")).unwrap(),
        "models\n"
    );
    fs::write(&agy, "#!/bin/sh\necho invalid\n").unwrap();
    assert_eq!(models(true).await, listed);
    cfg["acp"][0]["command"] = json!(["different"]);
    fs::write(path, cfg.to_string()).unwrap();
    assert!(
        !models(false)
            .await
            .to_string()
            .contains("vendor/model-high")
    );
}

#[tokio::test]
async fn saved_access_is_explicit_and_invalid_values_never_fall_back() {
    let cli = Cli::new();
    let access = || cli.run(&["access", "--json"]);
    assert_eq!(decode(&success(access().await))["access"], "full-access");
    assert!(!cli.home().join("config.json").exists());
    cli.use_local("http://127.0.0.1:1/v1").await;
    let path = cli.home().join("config.json");
    let before = decode(&fs::read_to_string(&path).unwrap());
    success(cli.run(&["access", "read-only"]).await);
    assert_eq!(decode(&success(access().await))["access"], "read-only");
    let report = decode(&success(cli.run(&["config", "--json"]).await));
    assert_eq!(report["access"], "read-only");
    assert!(
        report["effective"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t != "bash" && t != "edit" && t != "write")
    );
    assert!(!cli.run(&["access", "auto"]).await.status.success());
    assert!(
        !cli.run(&["--full-access", "rpc", "--read-only"])
            .await
            .status
            .success()
    );
    let mut saved = decode(&fs::read_to_string(&path).unwrap());
    assert_eq!(saved["default_model"], before["default_model"]);
    assert_eq!(saved["providers"], before["providers"]);
    assert_eq!(saved["access"], "read-only");
    saved["access"] = json!("unknown");
    fs::write(path, saved.to_string()).unwrap();
    assert!(!access().await.status.success());
}

#[tokio::test]
async fn config_reports_worktree_settings() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["worktree"] = json!({"enabled": true, "dir": "managed"});
    fs::write(path, cfg.to_string()).unwrap();
    let report = decode(&success(cli.run(&["config", "--json"]).await));
    assert_eq!(report["worktree"], cfg["worktree"]);
    let text = success(cli.run(&["config"]).await);
    assert!(
        text.contains("Worktree: enabled\n  Directory: managed"),
        "{text}"
    );
}

#[tokio::test]
async fn invalid_windows_are_never_reported_as_effective() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let path = cli.home().join("config.json");
    let saved = decode(&fs::read_to_string(&path).unwrap());
    for field in ["context_window", "reported_context_window"] {
        let mut cfg = saved.clone();
        cfg["providers"][0]["models"][0][field] = json!(0);
        cfg["compaction"]["context_window"] = json!(16000);
        fs::write(&path, cfg.to_string()).unwrap();
        let report = decode(&success(cli.run(&["config", "--json"]).await));
        assert!(report["route_error"].is_string());
        assert!(report["effective"]["context_window"].is_null());
        assert_eq!(report["effective"]["context_window_source"], "unknown");
    }
}

#[tokio::test]
async fn config_distinguishes_saved_and_effective_context_window() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["providers"][0]["models"][0]["context_window"] = json!(262_144);
    cfg["compaction"]["context_window"] = json!(131_072);
    cfg["compaction"]["hints"] = json!(true);
    fs::write(&path, cfg.to_string()).unwrap();
    let saved = fs::read_to_string(&path).unwrap();

    let report = decode(&success(cli.run(&["config", "--json"]).await));
    assert_eq!(report["compaction"]["context_window"], 131_072);
    assert_eq!(report["compaction"]["hints"], true);
    assert_eq!(report["effective"]["context_window"], 262_144);
    assert_eq!(report["effective"]["context_window_source"], "route");
    assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    let text = success(cli.run(&["config"]).await);
    assert!(text.contains("Context window: 262144 (route)"), "{text}");
    assert!(text.contains("Saved context window: 131072"), "{text}");

    cfg["providers"][0]["models"][0]
        .as_object_mut()
        .unwrap()
        .remove("context_window");
    fs::write(&path, cfg.to_string()).unwrap();
    let report = decode(&success(cli.run(&["config", "--json"]).await));
    assert_eq!(report["compaction"]["context_window"], 131_072);
    assert_eq!(report["effective"]["context_window"], 131_072);
    assert_eq!(report["effective"]["context_window_source"], "config");

    cfg["compaction"]["context_window"] = Value::Null;
    fs::write(&path, cfg.to_string()).unwrap();
    let report = decode(&success(cli.run(&["config", "--json"]).await));
    assert!(report["compaction"]["context_window"].is_null());
    assert!(report["effective"]["context_window"].is_null());
    assert_eq!(report["effective"]["context_window_source"], "unknown");
}

#[tokio::test]
async fn compaction_errors_identify_the_source_and_respect_disable() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["compaction"]["model"] = json!("bad-saved");
    fs::write(path, cfg.to_string()).unwrap();
    for (args, source, token) in [
        (
            &["rpc", "--no-session"][..],
            "config.json: compaction.model",
            "bad-saved",
        ),
        (
            &["rpc", "--no-compaction", "--compaction-model", "bad-cli"],
            "--compaction-model",
            "bad-cli",
        ),
        (
            &["rpc", "--tools", "+compact", "--no-compaction"],
            "--tools",
            "--no-compaction",
        ),
    ] {
        let out = cli.run(args).await;
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && msg.contains(source) && msg.contains(token),
            "{args:?}: {msg}"
        );
    }
    success(
        cli.run(&["rpc", "--no-session", "--no-compaction", "--tools=-compact"])
            .await,
    );
}

#[tokio::test]
async fn rejects_mode_flags_across_subcommand_boundary() {
    let cli = Cli::new();
    for args in [
        &["--session", "wrong.db", "-p", "fix", "--no-session"][..],
        &["--no-session", "-p", "fix", "--session", "wrong.db"],
        &["-p", "fix", "--fullscreen"],
        &["--print", "rpc"],
        &["config", "--read-only"],
        &["--session", "wrong.db", "inspect", "missing.db"],
        &["models", "--no-session"],
        &["--resume", "config"],
        &["-r", "--no-session"],
        &["--resume", "-p", "fix"],
        &["--resume", "--session", "wrong.db"],
        &["--continue", "--session", "wrong.db", "-p", "fix"],
        &["-c", "--no-session", "-p", "fix"],
        &["-c", "-r"],
        &["--recover-turn", "--no-session", "-p", "fix"],
        &["--recover-turn", "-p", "fix"],
        &["--recover-turn", "--session", "wrong.db", "rpc"],
        &["--no-worktree", "config"],
        &["config", "--no-worktree"],
        &["acp", "connect", "--no-worktree", "peer"],
        &["rpc", "--continue", "--no-session"],
        &["rpc", "--recover-turn", "--session", "wrong.db"],
        &["acp", "--session", "wrong.db"],
        &["acp", "--worktree"],
        &["acp", "--json"],
        &["--model", "openai/test", "use", "openai", "test"],
        &["login", "--no-browser", "--device-auth"],
        &["login", "--tools", "read"],
        &["logout", "--thinking", "low"],
        &["--read-only", "login"],
        &["login", "--model", "openai-codex/test"],
        &["logout", "--session", "wrong.db"],
        &["login", "--no-session"],
        &["logout", "--continue"],
        &["--resume", "login"],
        &["login", "--no-instructions"],
        &["login", "--json"],
        &["--json", "logout"],
    ] {
        let out = cli.run(args).await;
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty());
    }
    assert!(!cli.home().exists());
}

#[tokio::test]
async fn reported_limits_belong_to_the_connection_not_the_model_id() {
    let cli = Cli::new();
    success(
        cli.run(&[
            "use",
            "lab",
            "one",
            "--endpoint",
            "http://localhost/v1",
            "--context-window",
            "8192",
        ])
        .await,
    );
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["providers"][0]["models"][0]["reported_context_window"] = json!(65536);
    for (flag, value, expected) in [
        ("--endpoint", "http://localhost/v1", json!(65536)),
        ("--api-key-env", "OTHER_ACCOUNT", json!(null)),
        ("--chat-token-field", "max_tokens", json!(null)),
    ] {
        fs::write(&path, cfg.to_string()).unwrap();
        let route = decode(&success(
            cli.run(&["use", "lab", "one", flag, value, "--json"]).await,
        ));
        assert_eq!(route["reported_context_window"], expected, "{flag}");
        assert_eq!(route["context_window"], 8192);
    }
}

#[tokio::test]
async fn equivalent_endpoint_keeps_the_account_and_siblings_on_one_connection() {
    let cli = Cli::new();
    let base = "http://127.0.0.1:8001/v1";
    success(
        cli.run(&[
            "use",
            "lab",
            "a",
            "--endpoint",
            base,
            "--api-key-env",
            "LAB_KEY",
        ])
        .await,
    );
    success(cli.run(&["use", "lab", "b"]).await);
    let selected = decode(&success(
        cli.run(&[
            "use",
            "lab",
            "a",
            "--endpoint",
            &format!("{base}/"),
            "--json",
        ])
        .await,
    ));
    assert_eq!(selected["api_key_env"], "LAB_KEY");
    success(cli.run(&["use", "lab", "c"]).await);
    let cfg = decode(&fs::read_to_string(cli.home().join("config.json")).unwrap());
    assert_eq!(cfg["providers"].as_array().unwrap().len(), 1);
    let moved = decode(&success(
        cli.run(&[
            "use",
            "lab",
            "a",
            "--endpoint",
            &format!("{base}//"),
            "--json",
        ])
        .await,
    ));
    assert!(moved["api_key_env"].is_null());
}

#[tokio::test]
async fn custom_models_share_only_an_unambiguous_connection() {
    let cli = Cli::new();
    let base = "http://127.0.0.1:8080/v1";
    let first = decode(&success(
        cli.run(&[
            "use",
            "lab",
            "one",
            "--endpoint",
            base,
            "--api-key-env",
            "LAB_KEY",
            "--context-window",
            "64000",
            "--json",
        ])
        .await,
    ));
    let next = decode(&success(
        cli.run(&["use", "lab", "vendor/two", "--json"]).await,
    ));
    assert_eq!(next["endpoint"], base);
    assert_eq!(next["api_key_env"], "LAB_KEY");
    assert_eq!(first["wire"], "chat");
    assert_eq!(next["wire"], first["wire"]);
    assert_eq!(next["model"], "vendor/two");
    assert!(next["context_window"].is_null());

    let other = decode(&success(
        cli.run(&[
            "use",
            "lab",
            "three",
            "--endpoint",
            "http://127.0.0.1:9999/v1",
            "--json",
        ])
        .await,
    ));
    assert!(other["api_key_env"].is_null());
    let path = cli.home().join("config.json");
    let before = fs::read(&path).unwrap();
    let failed = cli
        .run(&["--model", "lab/four", "-p", "must not send"])
        .await;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("ion use lab four --endpoint"));
    let failed = cli.run(&["use", "lab", "four"]).await;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("--endpoint"));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(
        decode(&success(cli.run(&["use", "lab", "one", "--json"]).await)),
        first
    );
}

#[tokio::test]
async fn use_saves_context_window_and_preserves_pricing_when_reselecting() {
    let cli = Cli::new();
    let out = cli
        .run(&[
            "use",
            "local",
            "test",
            "--wire",
            "chat",
            "--endpoint",
            "http://127.0.0.1:8000/v1",
            "--context-window",
            "262144",
            "--json",
        ])
        .await;
    assert_eq!(decode(&success(out))["context_window"], 262_144);
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    let pricing = json!({"input": 0.0, "output": 0.0, "cache_read": 0.0, "cache_write": 0.0});
    cfg["providers"][0]["models"][0]["pricing"] = pricing.clone();
    fs::write(&path, cfg.to_string()).unwrap();
    for (args, win) in [
        (&["use", "local", "test", "--json"][..], 262_144),
        (
            &[
                "--context-window",
                "128000",
                "use",
                "local",
                "test",
                "--json",
            ],
            128_000,
        ),
    ] {
        let r = decode(&success(cli.run(args).await));
        assert_eq!(r["context_window"], win);
        assert_eq!(r["pricing"], pricing);
        let cfg = decode(&fs::read_to_string(&path).unwrap());
        assert_eq!(cfg["default_model"], "local/test");
        assert_eq!(cfg["providers"].as_array().unwrap().len(), 1);
        let models = cfg["providers"][0]["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "test");
        assert_eq!(models[0]["context_window"], win);
        assert_eq!(models[0]["pricing"], pricing);
    }
}

#[tokio::test]
async fn acp_resolves_the_model_per_session_not_at_handshake() {
    use ion_session::{CommitPlan, Entry, Journal, SqliteJournal};
    let cli = Cli::new();
    let connect = || async {
        let mut acp = Pipe::spawn(&cli, &["acp"]);
        let init = acp
            .request(json!({
                "jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"protocolVersion":1}
            }))
            .await;
        assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
        acp
    };
    let new = json!({"jsonrpc":"2.0", "id":2, "method":"session/new",
        "params":{"cwd":cli.path(), "mcpServers":[]}});
    let unavailable = |reply: Value| {
        let err = reply["error"]["message"].as_str().unwrap();
        assert!(
            err.contains("ion login") && err.contains("ion use PROVIDER MODEL"),
            "{err}"
        );
    };

    let mut acp = connect().await;
    unavailable(acp.request(new.clone()).await);
    acp.finish().await;

    cli.use_local("http://127.0.0.1:1/v1").await;
    let mut acp = connect().await;
    let created = acp.request(new.clone()).await;
    let id = created["result"]["sessionId"].as_str().unwrap();
    acp.finish().await;
    // Bind the journal without contacting a provider.
    {
        let mut db =
            SqliteJournal::open_existing(cli.home().join("sessions").join(id).join("journal.db"))
                .unwrap();
        let model = ion_ai::ModelRef {
            provider: ion_ai::ProviderId("local".into()),
            model: ion_ai::ModelId("test".into()),
        };
        db.commit(CommitPlan::new(
            &db.head().unwrap(),
            vec![Entry::ModelSelected {
                destination: Some({
                    let home = ion_harness::config::IonHome::new(cli.home());
                    let route = home.load().unwrap().active().unwrap();
                    ion_agent::ExecutionBackend::Model(
                        ion_harness::routes::bind(&home, &route).unwrap().0,
                    )
                    .destinations(&Default::default())
                }),
                model,
                peer_id: None,
            }],
        ))
        .unwrap();
    }

    success(cli.run(&["use", "openai", "fixture"]).await);
    let mut acp = connect().await;
    unavailable(acp.request(new).await);
    let loaded = acp
        .request(json!({"jsonrpc":"2.0", "id":3, "method":"session/load",
        "params":{"cwd":cli.path(), "sessionId":id, "mcpServers":[]}}))
        .await;
    assert!(loaded["result"].is_object(), "{loaded}");
    acp.finish().await;

    // A new connection sees the replacement configuration, but session/load
    // must not accept the old journal under that new recipient.
    cli.use_local("http://127.0.0.1:2/v1").await;
    let mut acp = connect().await;
    let denied = acp
        .request(json!({"jsonrpc":"2.0","id":4,"method":"session/load",
        "params":{"cwd":cli.path(),"sessionId":id,"mcpServers":[]}}))
        .await;
    assert!(
        denied["error"]["message"]
            .as_str()
            .unwrap()
            .contains("destination changed"),
        "{denied}"
    );
    acp.finish().await;
}

#[tokio::test]
async fn stdio_protocols_accept_default_tools_and_codemode_exclusion() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    for mode in ["rpc", "acp"] {
        success(cli.run(&[mode, "--no-session"]).await);
        success(
            cli.run(&[mode, "--no-session", "--tools", "-codemode"])
                .await,
        );
    }
}

#[tokio::test]
async fn startup_rejects_invalid_api_key_header_and_model() {
    let cli = Cli::new();
    success(cli.run(&["use", "openai", "fixture"]).await);
    let out = run(cli
        .cmd(["--no-session", "-p", "fix"])
        .env("OPENAI_API_KEY", "secret\r\ninjected"))
    .await;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(msg.contains("invalid API key header"));
    assert!(!msg.contains("secret"));

    assert!(
        !cli.run(&["use", "google", "invalid/model"])
            .await
            .status
            .success()
    );
    success(cli.run(&["use", "google", "models/fixture"]).await);
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    assert_eq!(cfg["providers"][1]["id"], "google");
    cfg["providers"][1]["models"][0]["id"] = json!("invalid/model");
    cfg["default_model"] = json!("google/invalid/model");
    fs::write(path, cfg.to_string()).unwrap();
    let out = run(cli
        .cmd(["--no-session", "-p", "fix"])
        .env("GEMINI_API_KEY", "fixture-key"))
    .await;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid Gemini model ID"));
}

#[tokio::test]
async fn inspection_and_save_locate_invalid_routes_without_blocking_repair() {
    let cli = Cli::new();
    success(cli.run(&["use", "openai", "first"]).await);
    success(cli.run(&["use", "openai", "second"]).await);
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["providers"][0]["models"][0]["context_window"] = json!(0);
    let invalid = cfg.to_string();
    fs::write(&path, &invalid).unwrap();
    let report = decode(&success(cli.run(&["config", "--json"]).await));
    assert_eq!(report["active"], "openai/second");
    assert!(
        report["route_error"]
            .as_str()
            .unwrap()
            .contains("providers[0].models[0]")
    );
    for args in [&["models"][..], &["use", "openai", "third"]] {
        let out = cli.run(args).await;
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && out.stdout.is_empty(), "{args:?}");
        assert!(msg.contains(path.to_str().unwrap()), "{msg}");
        assert!(
            msg.contains("providers[0].models[0]") && msg.contains("context window"),
            "{msg}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
    success(
        cli.run(&["use", "openai", "first", "--context-window", "8192"])
            .await,
    );
    let report = decode(&success(cli.run(&["config", "--json"]).await));
    assert!(report.get("route_error").is_none());
}

#[tokio::test]
async fn concurrent_use_preserves_all_routes_and_models_lists_builtin_routes() {
    let cli = Cli::new();
    let ids = ["first", "second", "third", "fourth"];
    let mut children = tokio::task::JoinSet::new();
    for id in ids {
        let mut cmd = cli.cmd(["use", "openai", id]);
        children.spawn(async move { success(run(&mut cmd).await) });
    }
    while let Some(out) = children.join_next().await {
        out.unwrap();
    }
    let text = success(cli.run(&["models"]).await);
    let models = decode(&success(cli.run(&["models", "--json"]).await));
    let providers = models["providers"].as_array().unwrap();
    assert_eq!(providers.len(), ion_harness::config::PROVIDERS.len());
    let codex = providers
        .iter()
        .find(|p| p["id"] == "openai-codex")
        .unwrap();
    assert_eq!(codex["wire"], "codex");
    assert!(codex["credential"].is_null());
    assert_eq!(models["codex_auth"]["status"], "signed_out");
    assert!(
        text.contains("openai-codex (subscription, CodexResponses)  signed out (run ion login)")
    );
    assert_eq!(models["routes"].as_array().unwrap().len(), ids.len());
    for id in ids {
        assert!(text.contains(&format!("openai/{id} ")));
        assert!(
            models["routes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| { r["provider"] == "openai" && r["model"] == id })
        );
    }
}

#[tokio::test]
async fn child_inspection_lists_only_direct_origins_and_reports_unverified_files() {
    use ion_session::{DelegationOrigin, OccurrenceId, Seq, SessionId, SqliteJournal};

    let cli = Cli::new();
    let root = SessionId("parent".into());
    let _writer = SqliteJournal::open_new(cli.path().join("root.db"), root.clone()).unwrap();
    let list = ["inspect", "root.db", "--children", "--json"];
    let empty = decode(&success(cli.run(&list).await));
    assert_eq!(empty["children"], json!([]));
    let dir = cli.path().join(".ion-children");
    assert!(!dir.exists());
    fs::create_dir(&dir).unwrap();
    let create = |parent: &SessionId| {
        let id = SessionId(uuid::Uuid::now_v7().to_string());
        SqliteJournal::open_new_delegated(
            dir.join(format!("{}.db", id.0)),
            id.clone(),
            None,
            DelegationOrigin {
                parent: parent.clone(),
                occurrence: OccurrenceId {
                    seq: Seq(4),
                    idx: 0,
                },
            },
        )
        .unwrap();
        id
    };
    let first = create(&root);
    let second = create(&root); // One SDK call can spawn multiple children.
    let grandchild = create(&first);
    create(&SessionId("another-parent".into()));
    fs::write(dir.join("broken.db"), b"not a journal").unwrap();
    let renamed = create(&root);
    fs::rename(dir.join(format!("{}.db", renamed.0)), dir.join("copy.db")).unwrap();
    let view = decode(&success(cli.run(&list).await));
    assert_eq!(view["skipped"], 2);
    let ids: Vec<_> = view["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| &c["child_id"])
        .collect();
    let mut expected = [&first.0, &second.0];
    expected.sort();
    assert_eq!(ids, expected);
    let path = format!(".ion-children/{}.db", first.0);
    let view = decode(&success(
        cli.run(&["inspect", &path, "--children", "--json"]).await,
    ));
    assert_eq!(view["children"].as_array().unwrap().len(), 1);
    assert_eq!(view["children"][0]["child_id"], grandchild.0);

    #[cfg(unix)]
    {
        let moved = cli.path().join("moved");
        fs::rename(&dir, &moved).unwrap();
        std::os::unix::fs::symlink(moved, dir).unwrap();
        let out = cli.run(&list).await;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("symlink"));
    }
}

#[tokio::test]
async fn detached_inspect_reads_a_populated_journal_with_an_active_writer() {
    use ion_agent::{
        ContentPart, Message, ModelId, ModelProvider, ModelRef, ProviderId, Request, Role, Runtime,
        StreamFuture,
    };
    struct Waiting;
    impl ModelProvider for Waiting {
        fn stream(&self, _: std::sync::Arc<Request>) -> StreamFuture<'_> {
            Box::pin(std::future::pending())
        }
    }

    let cli = Cli::new();
    let rt = Runtime::builder(
        Waiting,
        ModelRef {
            provider: ProviderId("fixture".into()),
            model: ModelId("fixture".into()),
        },
    )
    .build()
    .unwrap();
    let path = cli.path().join("active.db");
    let session = rt.open_or_create(&path).await.unwrap();
    let turn = session
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Text("pending fixture".into())],
        })
        .await
        .unwrap()
        .turn();
    assert_eq!(session.status().await.unwrap().1, Some(turn));
    assert!(ion_session::SqliteJournal::open_existing(&path).is_err());
    let db = decode(&success(cli.run(&["inspect", "active.db", "--json"]).await));
    assert_eq!(db["turns"], 1);
    assert_eq!(
        db["entries"][0]["entry"]["input"]["parts"],
        json!([{"Text": "pending fixture"}])
    );
    assert!(ion_session::SqliteJournal::open_existing(&path).is_err());
    session
        .close_with(ion_agent::CloseMode::StopAndJoin)
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn protocol_exits_on_sigterm_with_stdin_open_and_private_session_files() {
    use rustix::process::{Pid, Signal, kill_process};
    use std::os::unix::fs::PermissionsExt;

    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:8080/v1").await;
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let root = cli.home().join("sessions");
    assert_eq!(mode(&root), 0o700);
    assert_eq!(mode(&cli.home().join("config.json")), 0o600);
    assert_eq!(mode(&cli.home().join("config.lock")), 0o600);
    fs::remove_dir(&root).unwrap();

    for protocol in ["rpc", "acp"] {
        let mut app = Pipe::spawn(&cli, &[protocol]);
        let db = if protocol == "rpc" {
            assert_eq!(
                app.request(json!({"id":"status", "cmd":"status"})).await["rev"],
                0
            );
            fs::read_dir(&root)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| p.extension() == Some("db".as_ref()))
                .unwrap()
        } else {
            app.request(json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}
            }))
            .await;
            let out = app
                .request(json!({
                    "jsonrpc":"2.0","id":2,"method":"session/new",
                    "params":{"cwd":cli.path(),"mcpServers":[]}
                }))
                .await;
            let dir = root.join(out["result"]["sessionId"].as_str().unwrap());
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join("cwd")), 0o600);
            dir.join("journal.db")
        };
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&db), 0o600);
        kill_process(
            Pid::from_raw(app.child.id().unwrap().try_into().unwrap()).unwrap(),
            Signal::TERM,
        )
        .unwrap();
        let status = timeout(Duration::from_secs(5), app.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success(), "{protocol}: {status}");
        assert!(ion_session::SqliteJournal::open_existing(db).is_ok());
        drop(app.tx);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn config_refuses_symlinks_fifos_and_oversized_files() {
    use std::os::unix::fs::symlink;

    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:8080/v1").await;
    let cfg = cli.home().join("config.json");
    let saved = cli.home().join("saved.json");
    fs::rename(&cfg, &saved).unwrap();
    symlink(&saved, &cfg).unwrap();
    let out = cli.run(&["models"]).await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("not a regular file")
    );
    fs::remove_file(&cfg).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&cfg)
            .status()
            .unwrap()
            .success()
    );
    let out = cli.run(&["models"]).await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("not a regular file")
    );
    fs::remove_file(&cfg).unwrap();
    fs::write(&cfg, vec![b' '; 1024 * 1024 + 1]).unwrap();
    let out = cli.run(&["models"]).await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("file exceeds")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn startup_reports_bad_workspace_instructions_and_supports_opt_out() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:8080/v1").await;
    fs::write(cli.path().join("AGENTS.md"), "fixture").unwrap();
    std::os::unix::fs::symlink("AGENTS.md", cli.path().join("AGENTS.override.md")).unwrap();
    let out = cli.run(&["rpc", "--no-session"]).await;
    assert!(out.stderr.is_empty());
    success(out);

    let path = cli.path().join("AGENTS.override.md");
    fs::remove_file(&path).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let out = cli.run(&["rpc", "--no-session"]).await;
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("warning:")
            && err.contains("AGENTS.override.md")
            && err.contains("not a regular file"),
        "{err}"
    );
    success(out);
    let out = cli.run(&["rpc", "--no-session", "--no-instructions"]).await;
    assert!(out.stderr.is_empty());
    success(out);
}

#[tokio::test]
async fn interrupted_saved_turn_requires_explicit_resume() {
    use ion_agent::{HttpProvider, Runtime};
    use ion_ai::{ContentPart, Message, ModelId, ModelRef, ProviderId, Role};
    use ion_harness::config::IonHome;
    use ion_session::{Event, Journal, SqliteJournal, TurnMachine, WallMs};

    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let home = IonHome::new(cli.home());
    let route = home.load().unwrap().active().unwrap();
    let rt = Runtime::builder(
        HttpProvider::new(home.resolve_endpoint(&route).unwrap()).unwrap(),
        ModelRef {
            provider: ProviderId(route.provider),
            model: ModelId(route.model),
        },
    )
    .cwd(cli.path())
    .tools(
        ion_harness::select_tools(
            Default::default(),
            ion_harness::ToolSelection {
                access: ion_harness::Access::ReadOnly,
                ..Default::default()
            },
            vec![],
        )
        .unwrap(),
    )
    .build()
    .unwrap();
    let path = home.sessions().join("passive.db");
    rt.open_or_create(&path)
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
    let mut db = SqliteJournal::open_existing(&path).unwrap();
    let start = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("original".into())],
            },
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    db.commit(start.into_plan().unwrap()).unwrap();
    let stop = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::StopRequested {
            target: ion_session::ExecutionId::current(&db.head().unwrap()).unwrap(),
            wall_ms: WallMs(2),
        },
    )
    .unwrap();
    db.commit(stop.into_plan().unwrap()).unwrap();
    let before = db.head().unwrap();
    let pending = before.active.as_ref().unwrap();
    drop(db);

    let args = [
        "-c",
        "--no-instructions",
        "--read-only",
        "--tools",
        "-compact",
        "--json",
    ];
    let out = run(cli.cmd(args).args(["-p", "follow-up"])).await;
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8(out.stderr).unwrap().contains(&format!(
        "session has an interrupted turn (turn {}, generation {})",
        pending.turn.0, pending.generation,
    )));
    assert_eq!(
        SqliteJournal::open_existing(&path).unwrap().head().unwrap(),
        before
    );

    let out = run(cli.cmd(args).args(["-p", "", "--recover-turn"])).await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("turn stopped")
    );
    let rows: Vec<_> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(decode)
        .collect();
    assert!(
        rows.iter()
            .any(|row| row["record"]["entry"]["kind"] == "turn_resumed"
                && row["record"]["entry"]["generation"] == pending.generation + 1)
    );
    assert_eq!(rows.last().unwrap()["outcome"], "Stopped");
    assert!(
        SqliteJournal::open_existing(path)
            .unwrap()
            .head()
            .unwrap()
            .active
            .is_none()
    );
    assert!(
        success(
            run(cli
                .cmd(["--session"])
                .arg(home.sessions().join("passive.db"))
                .args(["-p", "--recover-turn"]))
            .await
        )
        .is_empty()
    );
}
