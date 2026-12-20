use super::*;

#[tokio::test]
async fn auth_commands_without_provider_require_a_tty_or_explicit_name() {
    let cli = Cli::new();
    let out = cli.run(&["login"]).await;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains(
        "specify a provider: ion login <openai-codex|openai|anthropic|google|deepseek|openrouter|xiaomi|meta>"
    ));
    assert!(!cli.home().exists());
    assert_eq!(
        checked(cli.run(&["logout"]).await).trim(),
        "No stored credentials in auth.json (environment variables are unchanged)."
    );
    checked(piped_key(&cli, "anthropic", b"fixture-key\n").await);
    let out = cli.run(&["logout"]).await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("specify a provider: ion logout <provider>")
    );
    for flag in ["--no-browser", "--device-auth"] {
        let out = cli.run(&["login", "anthropic", flag]).await;
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("--no-browser and --device-auth only apply to openai-codex")
        );
    }
}

async fn piped_key(cli: &Cli, provider: &str, key: &[u8]) -> Output {
    let mut p = cli
        .cmd(["login", provider])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut tx = p.stdin.take().unwrap();
    timeout(WAIT, async {
        tx.write_all(key).await.unwrap();
        p.wait_with_output().await.unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn piped_key_is_bounded_and_invalid_input_leaves_existing_key_unchanged() {
    let cli = Cli::new();
    checked(
        piped_key(
            &cli,
            "anthropic",
            format!("{}\r\n", "x".repeat(8192)).as_bytes(),
        )
        .await,
    );
    let path = cli.home().join("auth.json");
    let doc = fs::read(&path).unwrap();
    for key in [
        vec![b'x'; 8194],
        b"\n".to_vec(),
        b"secret\t\n".to_vec(),
        b"secret\xff\n".to_vec(),
    ] {
        let out = piped_key(&cli, "anthropic", &key).await;
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("secret"));
        assert_eq!(fs::read(&path).unwrap(), doc);
    }
}

#[tokio::test]
async fn curated_api_key_providers_login_use_and_report_env_credentials_offline() {
    let cli = Cli::new();
    for (provider, env, model, endpoint) in [
        (
            "deepseek",
            "DEEPSEEK_API_KEY",
            "deepseek-flash",
            "https://api.deepseek.com",
        ),
        (
            "openrouter",
            "OPENROUTER_API_KEY",
            "moonshotai/kimi-k2.7-code",
            "https://openrouter.ai/api/v1",
        ),
    ] {
        assert_eq!(
            checked(piped_key(&cli, provider, b"fixture-key\n").await).trim(),
            format!("Saved API key for {provider}")
        );
        checked(cli.run(&["use", provider, model]).await);
        let config = decode(&fs::read_to_string(cli.home().join("config.json")).unwrap());
        assert_eq!(config["default_model"], format!("{provider}/{model}"));
        let connection = config["providers"].as_array().unwrap().last().unwrap();
        assert_eq!(connection["id"], provider);
        assert_eq!(connection["models"][0]["id"], model);
        assert_eq!(connection["wire"], "chat");
        assert_eq!(connection["endpoint"], endpoint);
        assert_eq!(
            connection["chat_token_field"],
            if provider == "deepseek" {
                json!("max_tokens")
            } else {
                Value::Null
            }
        );
        let out = checked(cli.run(&["models"]).await);
        assert!(out.contains(&format!("{provider}/{model}")));
        let text = checked(run(cli.cmd(["models"]).env(env, "env-secret")).await);
        assert!(text.contains(&format!("{env} (set)")));
        assert!(!text.contains("env-secret"));
        let doc = decode(&checked(
            run(cli.cmd(["models", "--json"]).env(env, "env-secret")).await,
        ));
        let row = doc["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == provider)
            .unwrap();
        assert_eq!(row["wire"], "chat");
        assert_eq!(row["api_key_env"], env);
        assert_eq!(row["credential"]["env"], env);
        assert_eq!(row["credential"]["present"], true);
        assert_eq!(row["credential"]["saved"], true);
        assert!(doc.to_string().find("env-secret").is_none());
    }
}

#[tokio::test]
async fn piped_anthropic_key_works_offline_and_against_loopback() {
    let cli = Cli::new();
    let line = format!("{ANTHROPIC_KEY}\n");
    assert_eq!(
        checked(piped_key(&cli, "anthropic", line.as_bytes()).await).trim(),
        "Saved API key for anthropic"
    );
    let path = cli.home().join("auth.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    checked(cli.run(&["use", "anthropic", "test"]).await);
    assert!(checked(cli.run(&["models"]).await).contains("saved in auth.json"));
    assert!(
        checked(run(cli.cmd(["models"]).env("ANTHROPIC_API_KEY", API_KEY)).await)
            .contains("ANTHROPIC_API_KEY (set)")
    );
    login_device(&cli).await;
    let before = decode(&fs::read_to_string(&path).unwrap());

    let sock = listen().await;
    let endpoint = format!("{}/v1", url(&sock));
    checked(
        cli.run(&[
            "use",
            "loop-claude",
            "test",
            "--wire",
            "anthropic",
            "--endpoint",
            &endpoint,
        ])
        .await,
    );
    checked(piped_key(&cli, "loop-claude", line.as_bytes()).await);
    let (out, ()) = tokio::join!(cli.run(&["-p", "hello", "--no-session"]), async {
        let (conn, hdr, req) = request(&sock, "/v1/messages").await;
        assert_eq!(hdr["x-api-key"], ANTHROPIC_KEY);
        assert_eq!(decode(&req)["model"], "test");
        respond(conn, "200 OK", "text/event-stream", concat!(
            "data: {\"type\":\"message_start\"}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Claude reply\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        )).await;
    });
    assert_eq!(checked(out).trim(), "Claude reply");
    assert_eq!(
        checked(cli.run(&["logout", "anthropic"]).await).trim(),
        "Removed stored API key for anthropic (environment variables are unchanged)"
    );
    let doc = decode(&fs::read_to_string(path).unwrap());
    assert!(doc["api_keys"]["anthropic"].is_null());
    assert_eq!(doc["api_keys"]["loop-claude"], ANTHROPIC_KEY);
    assert_eq!(doc["openai_codex"], before["openai_codex"]);
}
