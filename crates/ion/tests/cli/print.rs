use super::*;

async fn capture(cli: &Cli, sock: &TcpListener, args: &[&str], stdin: &str) -> (String, Value) {
    let run = invoke(cli, args, stdin);
    let events = answer("ok", "stop");
    let req = request(sock, &events);
    let (out, req) = timeout(WAIT, async { tokio::join!(run, req) })
        .await
        .unwrap();
    (success(out), req)
}

async fn invoke(cli: &Cli, args: &[&str], stdin: &str) -> Output {
    let mut child = cli
        .cmd(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut tx = child.stdin.take().unwrap();
    tx.write_all(stdin.as_bytes()).await.unwrap();
    drop(tx);
    child.wait_with_output().await.unwrap()
}

#[tokio::test]
async fn stdin_size_error_precedes_decoding_a_split_utf8_character() {
    let text = format!("{}é", "a".repeat(1024 * 1024));
    let out = invoke(&Cli::new(), &["--print"], &text).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("stdin exceeds 1 MiB"));
}

fn answer(text: &str, reason: &str) -> [Value; 2] {
    [
        json!({"choices":[{"index":0,"delta":{"content":text}}]}),
        json!({"choices":[{"index":0,"finish_reason":reason}]}),
    ]
}

#[cfg(unix)]
#[tokio::test]
async fn headless_sse_repairs_a_failing_check_and_preserves_evidence() {
    use super::super::shipping;

    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    shipping::setup(cli.path());
    let steps = shipping::steps();
    let reply = shipping::REPLY;
    let server = async {
        let mut requests = Vec::new();
        for (id, name, args, _) in &steps {
            let call = json!({
                "index":0,"id":id,"function":{"name":name,"arguments":args.to_string()}
            });
            let events = [
                json!({"choices":[{"index":0,"delta":{"tool_calls":[call]}}]}),
                json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
            ];
            requests.push(request(&sock, &events).await);
        }
        requests.push(request(&sock, &answer(reply, "stop")).await);
        requests
    };
    let mut cmd = cli.cmd([
        "--session",
        "shipping.db",
        "--cwd",
        "workspace",
        "-p",
        shipping::PROMPT,
    ]);
    // Keep any spilled shell logs inside the disposable fixture.
    cmd.env("TMPDIR", cli.path());
    let (out, requests) = timeout(WAIT, async { tokio::join!(run(&mut cmd), server) })
        .await
        .unwrap();
    assert_eq!(success(out).trim(), reply);
    shipping::verify(cli.path(), |i, id, view| {
        let msg = requests[i + 1]["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(msg["role"], "tool");
        assert_eq!(msg["tool_call_id"], id);
        let content = msg["content"].as_str().unwrap();
        if steps[i].3.is_error() {
            assert_eq!(content, format!("[Tool error]\n{view}"));
        } else {
            assert_eq!(content, view);
        }
    });
}

#[tokio::test]
async fn reopening_on_another_route_does_not_export_the_previous_models_reasoning() {
    let sock = listen().await;
    let cli = Cli::new();
    let url = format!("http://{}/v1", sock.local_addr().unwrap());
    for (provider, model) in [("local", "a"), ("local", "b"), ("peer", "a")] {
        success(
            cli.run(&["use", provider, model, "--wire", "chat", "--endpoint", &url])
                .await,
        );
    }
    for name in ["left", "right"] {
        fs::write(cli.path().join(name), format!("contents of {name}")).unwrap();
    }
    let run = cli.run(&[
        "--session",
        "replay.db",
        "--model",
        "local/a",
        "-p",
        "read both",
    ]);
    let serve = async {
        let calls: Vec<_> = ["left", "right"].iter().enumerate().map(|(i, name)| json!({
            "index":i,"id":format!("call_{name}"),"function":{"name":"read","arguments":json!({"path":name}).to_string()}
        })).collect();
        request(&sock, &[
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"private-replay-sentinel","content":"Reading both files.","tool_calls":calls}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]})
        ]).await;
        request(&sock, &answer("Read both.", "stop")).await
    };
    let (out, same) = timeout(WAIT, async { tokio::join!(run, serve) })
        .await
        .unwrap();
    success(out);
    let mut same = Some(same);
    for route in ["local/a", "local/b", "peer/a", "local/a"] {
        let req = match same.take() {
            Some(req) => req,
            None => {
                capture(
                    &cli,
                    &sock,
                    &["--session", "replay.db", "--model", route, "-p", "continue"],
                    "",
                )
                .await
                .1
            }
        };
        let messages = msgs(&req);
        let at = messages
            .iter()
            .position(|m| m["content"] == "Reading both files.")
            .unwrap();
        let msg = &messages[at];
        if route == "local/a" {
            assert_eq!(msg["reasoning_content"], "private-replay-sentinel");
        } else {
            assert!(
                !req.to_string().contains("private-replay-sentinel"),
                "{route} received earlier reasoning"
            );
        }
        for (i, name) in ["left", "right"].iter().enumerate() {
            let result = &messages[at + i + 1];
            assert_eq!(result["role"], "tool");
            assert_eq!(msg["tool_calls"][i]["id"], result["tool_call_id"]);
            assert!(
                result["content"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("contents of {name}"))
            );
        }
    }
    let peer = listen().await;
    let replacement = format!("http://{}/v1", peer.local_addr().unwrap());
    success(
        cli.run(&[
            "use",
            "local",
            "a",
            "--wire",
            "chat",
            "--endpoint",
            &replacement,
        ])
        .await,
    );
    let args = ["--session", "replay.db", "-p", "held"];
    let denied = tokio::select! {
        out = cli.run(&args) => out,
        _ = peer.accept() => panic!("history sent to replacement endpoint"),
    };
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("destination changed"));
    let (_, req) = capture(
        &cli,
        &peer,
        &[
            "--session",
            "replay.db",
            "--allow-destination-change",
            "--model",
            "local/a",
            "-p",
            "new endpoint",
        ],
        "",
    )
    .await;
    assert_eq!(req["model"], "a");
    let body = req.to_string();
    assert!(!body.contains("private-replay-sentinel"));
    for public in [
        "Reading both files.",
        "contents of left",
        "contents of right",
    ] {
        assert!(body.contains(public), "{public}");
    }

    let history = success(cli.run(&["inspect", "replay.db", "--json"]).await);
    assert!(history.contains("private-replay-sentinel"));
}

#[tokio::test]
async fn resume_refuses_a_replaced_compaction_recipient_before_any_request() {
    let cli = Cli::new();
    let primary = listen().await;
    let summary = listen().await;
    let other = listen().await;
    let configure = |addr| format!("http://{addr}/v1");
    for (id, sock) in [("main", &primary), ("summary", &summary)] {
        success(
            cli.run(&[
                "use",
                "local",
                id,
                "--wire",
                "chat",
                "--endpoint",
                &configure(sock.local_addr().unwrap()),
            ])
            .await,
        );
    }
    let args = [
        "--session",
        "bound.db",
        "--model",
        "local/main",
        "--compaction-model",
        "local/summary",
        "-p",
        "message",
    ];
    capture(&cli, &primary, &args, "").await;
    success(
        cli.run(&[
            "use",
            "local",
            "summary",
            "--wire",
            "chat",
            "--endpoint",
            &configure(other.local_addr().unwrap()),
        ])
        .await,
    );
    let out = tokio::select! {
        out = cli.run(&args) => out,
        _ = primary.accept() => panic!("changed summarizer should stop launch"),
        _ = other.accept() => panic!("replacement received history"),
    };
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("destination changed"));
    // Removing the separate recipient can only narrow disclosure.
    capture(
        &cli,
        &primary,
        &["--session", "bound.db", "-p", "same primary"],
        "",
    )
    .await;
}

#[tokio::test]
async fn settled_reopen_prefers_the_recorded_model_except_for_an_explicit_override() {
    let sock = listen().await;
    let cli = Cli::new();
    let url = format!("http://{}/v1", sock.local_addr().unwrap());
    cli.use_local(&url).await;
    let (_, req) = capture(&cli, &sock, &["-p", "first"], "").await;
    assert_eq!(req["model"], "test");
    let path = fs::read_dir(cli.home().join("sessions"))
        .unwrap()
        .map(|r| r.unwrap().path())
        .find(|p| p.extension().is_some_and(|s| s == "db"))
        .unwrap();
    let db = path.to_str().unwrap();
    success(
        cli.run(&["use", "peer", "other", "--wire", "chat", "--endpoint", &url])
            .await,
    );
    for (args, expected) in [
        (vec!["-c", "-p", "continue"], "test"),
        (vec!["--session", db, "-p", "resume"], "test"),
        (
            vec!["--session", db, "--agent", "ion", "-p", "native"],
            "test",
        ),
        (
            vec!["--session", db, "--model", "peer/other", "-p", "override"],
            "other",
        ),
        (vec!["-c", "-p", "again"], "other"),
    ] {
        let (_, req) = capture(&cli, &sock, &args, "").await;
        assert_eq!(req["model"], expected, "{args:?}");
    }
    success(cli.run(&["use", "local", "test"]).await);
    let cfg_path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&cfg_path).unwrap());
    cfg["providers"]
        .as_array_mut()
        .unwrap()
        .retain(|p| p["id"] != "peer");
    fs::write(cfg_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    let out = cli.run(&["-c", "-p", "do not silently reroute"]).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown route peer/other"));
    assert_eq!(
        sock.into_std().unwrap().accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn custom_launch_binds_only_for_saved_sessions_and_never_rebinds_on_resume() {
    let sock = listen().await;
    let cli = Cli::new();
    let url = format!("http://{}/v1", sock.local_addr().unwrap());
    cli.use_local(&url).await;
    let path = cli.home().join("config.json");
    let before = fs::read(&path).unwrap();
    let spec = "local/vendor/new:free";
    for mode in [&["--no-session"][..], &["--session", "custom.db"]] {
        let mut args = mode.to_vec();
        args.extend(["--model", spec, "-p", "hello"]);
        let (_, req) = capture(&cli, &sock, &args, "").await;
        assert_eq!(req["model"], "vendor/new:free");
        if mode[0] == "--no-session" {
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }
    let cfg = decode(&fs::read_to_string(&path).unwrap());
    assert_eq!(cfg["default_model"], "local/test");
    let models = &cfg["providers"][0]["models"];
    assert_eq!(models[0]["id"], "test");
    assert_eq!(models[1]["id"], "vendor/new:free");
    let resume = ["--session", "custom.db", "-p", "again"];
    let (_, req) = capture(&cli, &sock, &resume, "").await;
    assert_eq!(req["model"], "vendor/new:free");

    fs::write(&path, &before).unwrap();
    let out = cli.run(&resume).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown route local/vendor/new:free"));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(
        sock.into_std().unwrap().accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn routes_prefer_literal_ids_then_suffixes_then_explicit_thinking() {
    let sock = listen().await;
    let cli = Cli::new();
    let url = format!("http://{}/v1", sock.local_addr().unwrap());
    success(
        cli.run(&["use", "local", "vendor/model:free", "--endpoint", &url])
            .await,
    );
    for model in ["vendor/model:high", "vendor/model", "Test", "test"] {
        success(cli.run(&["use", "local", model]).await);
    }
    for (spec, thinking, model, effort) in [
        ("vendor/model:high", None, "vendor/model:high", None),
        ("local/vendor/model:high", None, "vendor/model:high", None),
        (
            "vendor/model:free:high",
            None,
            "vendor/model:free",
            Some("high"),
        ),
        ("local/Test:high", Some("low"), "Test", Some("low")),
        ("local/test:low", Some("off"), "test", None),
        ("vendor/model:off", None, "vendor/model", None),
    ] {
        let mut args = vec!["--no-session", "--model", spec, "-p", "fixture"];
        if let Some(level) = thinking {
            args.extend(["--thinking", level]);
        }
        let (_, req) = capture(&cli, &sock, &args, "").await;
        assert_eq!(req["model"], model);
        assert_eq!(req["reasoning_effort"].as_str(), effort);
    }
    for spec in ["test", "LOCAL/TEST:low", "gpt-6.3-astra"] {
        let out = cli.run(&["--model", spec, "-p", "fixture"]).await;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("ambiguous model"));
    }
}

#[tokio::test]
async fn configured_agent_prefix_never_falls_through_to_a_native_proxy() {
    let sock = listen().await;
    let cli = Cli::new();
    let url = format!("http://{}/v1", sock.local_addr().unwrap());
    success(
        cli.run(&["use", "local", "lab/worker", "--endpoint", &url])
            .await,
    );
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["acp"] = json!([{"id":"lab","command":["unused-agent"]}]);
    fs::write(&path, cfg.to_string()).unwrap();

    for spec in ["LAB/worker", "Lab/worker:high"] {
        let args = ["--no-session", "--model", spec, "-p", "held"];
        let out = tokio::select! {
            out = cli.run(&args) => out,
            _ = sock.accept() => panic!("sent {spec} to the proxy"),
        };
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("lab/worker"));
    }
    let (_, req) = capture(
        &cli,
        &sock,
        &[
            "--no-session",
            "--model",
            "local/lab/worker",
            "-p",
            "explicit",
        ],
        "",
    )
    .await;
    assert_eq!(req["model"], "lab/worker");
}

#[tokio::test]
async fn model_selection_accepts_literal_slashes_without_rebinding_saved_routes() {
    let sock = listen().await;
    let cli = Cli::new();
    let url = format!("http://{}/v1", sock.local_addr().unwrap());
    for (provider, model) in [("local", "vendor/model"), ("peer", "other")] {
        success(
            cli.run(&["use", provider, model, "--wire", "chat", "--endpoint", &url])
                .await,
        );
    }
    for spec in [
        "vendor/model",
        "VENDOR/MODEL",
        "LOCAL/VENDOR/MODEL",
        "vendor",
    ] {
        let (_, req) = capture(&cli, &sock, &["--model", spec, "-p", "fixture"], "").await;
        assert_eq!(req["model"], "vendor/model");
    }
    success(
        cli.run(&[
            "use",
            "vendor",
            "model",
            "--wire",
            "chat",
            "--endpoint",
            &url,
        ])
        .await,
    );
    let (_, req) = capture(
        &cli,
        &sock,
        &["--model", "vendor/model", "-p", "qualified"],
        "",
    )
    .await;
    assert_eq!(req["model"], "model");
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["default_model"] = Value::Null;
    cfg["providers"]
        .as_array_mut()
        .unwrap()
        .retain(|p| p["id"] != "vendor");
    fs::write(path, cfg.to_string()).unwrap();
    let out = cli.run(&["-c", "-p", "must not rebind"]).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown route vendor/model"));
}

fn msgs(req: &Value) -> &[Value] {
    req["messages"].as_array().unwrap()
}

fn tools(req: &Value) -> Vec<&str> {
    req["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn print_accepts_positionals_pipes_and_option_terminator() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    for (args, input, expected) in [
        (&["-p", "prompt"][..], "", "prompt"),
        (&["automatic print"], "", "automatic print"),
        (&["--print"], "from stdin\n", "from stdin"),
        (&["-p", "review this"], "diff\r\n", "diff\n\nreview this"),
        (&["-p", "--", "inspect"], "", "inspect"),
        (&["-p", "--", "-leading"], "", "-leading"),
    ] {
        let (out, req) = capture(&cli, &sock, args, input).await;
        assert_eq!(out, "ok\n");
        assert_eq!(msgs(&req).last().unwrap()["content"], expected);
    }
}

#[tokio::test]
async fn print_runs_turns_in_order_and_stops_on_noncompletion() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    for (reason, expected) in [("stop", 3), ("length", 2)] {
        let name = format!("{reason}.db");
        let args = ["-p", "a", "b", "c", "--session", &name, "--json"];
        let run = invoke(&cli, &args, "");
        let server = async {
            let first = request(&sock, &answer("answer a", "stop")).await;
            let second = request(&sock, &answer("answer b", reason)).await;
            assert_eq!(msgs(&first).last().unwrap()["content"], "a");
            assert_eq!(msgs(&second)[1]["content"], "a");
            assert_eq!(msgs(&second)[2]["content"], "answer a");
            assert_eq!(msgs(&second)[3]["content"], "b");
            if expected == 3 {
                let third = request(&sock, &answer("answer c", "stop")).await;
                assert_eq!(msgs(&third).last().unwrap()["content"], "c");
            }
        };
        let (out, ()) = timeout(WAIT, async { tokio::join!(run, server) })
            .await
            .unwrap();
        assert_eq!(out.status.success(), expected == 3, "{out:?}");
        let out = String::from_utf8(out.stdout).unwrap();
        let done: Vec<_> = out
            .lines()
            .map(decode)
            .filter(|row| row["type"] == "done")
            .collect();
        assert_eq!(done.len(), expected);
        for (i, row) in done.iter().enumerate() {
            assert_eq!(row["turn"], i + 1);
        }
        let db = decode(&success(cli.run(&["inspect", &name, "--json"]).await));
        assert_eq!(db["turns"], expected);
    }
}

#[tokio::test]
async fn tools_and_reasoning_are_reflected_in_the_provider_request() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let without_compact = &["bash", "edit", "read", "web_fetch", "write"][..];
    let core = &["bash", "compact", "edit", "read", "web_fetch", "write"][..];
    let read_only = &["find", "grep", "ls", "read"][..];
    for (extra, names) in [
        (&[][..], core),
        (&["--read-only"], read_only),
        (
            &["--exclude-tools", "web_search,web_fetch"],
            &["bash", "compact", "edit", "read", "write"],
        ),
        (
            &["-t", "+grep,-bash"],
            &["compact", "edit", "grep", "read", "web_fetch", "write"],
        ),
        (
            &["--tools", "grep,read,ls", "--exclude-tools", "grep"],
            &["ls", "read"],
        ),
        (
            &["--tools", "+subagent"],
            &[
                "bash",
                "compact",
                "edit",
                "read",
                "subagent",
                "web_fetch",
                "write",
            ],
        ),
        (
            &["--tools", "read,subagent", "--exclude-tools", "subagent"],
            &["read"],
        ),
        (&["--tools", "+compact"], core),
        (
            &["--read-only", "--tools", "+compact"],
            &["compact", "find", "grep", "ls", "read"],
        ),
        (&["--no-tools"], &[]),
        (&["--no-compaction"], without_compact),
        (&["--tools", "-compact"], without_compact),
        (&["--tools", "-codemode"], core),
        (&["--tools", "read,codemode"], &["codemode", "read"]),
        (
            &["--read-only", "--tools", "read,codemode"],
            &["codemode", "read"],
        ),
        (&["--exclude-tools", "codemode"], core),
        (&["--compaction-hints", "--tools", "read"], &["read"]),
    ] {
        let mut args = vec![
            "-p",
            "test",
            "--no-session",
            "--thinking",
            "high",
            "--max-output",
            "321",
            "--no-instructions",
        ];
        args.extend_from_slice(extra);
        let (_, req) = capture(&cli, &sock, &args, "").await;
        assert_eq!(tools(&req), names);
        if names.contains(&"codemode") {
            let code = req["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["function"]["name"] == "codemode")
                .unwrap();
            let params = &code["function"]["parameters"];
            assert_eq!(params["required"], json!(["code"]));
            assert_eq!(params["properties"]["code"]["type"], "string");
            assert_eq!(params["properties"]["input"]["type"], "object");
            assert_eq!(params["additionalProperties"], false);
        }
        assert_eq!(req["reasoning_effort"], "high");
        assert_eq!(req["max_completion_tokens"], 321);
        let system = msgs(&req)[0]["content"].as_str().unwrap();
        assert_eq!(system.contains("command_id"), names.contains(&"bash"));
        assert_eq!(
            system.contains("Read a file before editing"),
            names.contains(&"edit") && names.contains(&"read")
        );
        assert_eq!(
            system.contains("bash tool is disabled"),
            names.contains(&"codemode") && !names.contains(&"bash")
        );
        assert_eq!(
            system.contains("Delegate independent tasks"),
            names.contains(&"subagent")
        );
        assert!(system.contains("Verify changes before reporting success"));
        assert!(system.contains("expert coding assistant"));
        assert!(system.contains("<model>"));
        assert!(system.contains(req["model"].as_str().unwrap()));
        assert!(!system.contains("<tools>"));
    }

    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["default_tools"] = json!(["+subagent"]);
    fs::write(&path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    let report = decode(&success(cli.run(&["config", "--json"]).await));
    assert_eq!(report["subagents"], true);
    for (extra, names) in [
        (
            &[][..],
            &[
                "bash",
                "compact",
                "edit",
                "read",
                "subagent",
                "web_fetch",
                "write",
            ][..],
        ),
        (&["--tools", "-subagent"], core),
        (&["--tools", "read"], &["read"]),
        (&["--read-only"], read_only),
    ] {
        let mut args = vec!["-p", "test", "--no-session"];
        args.extend_from_slice(extra);
        let (_, req) = capture(&cli, &sock, &args, "").await;
        assert_eq!(tools(&req), names);
    }
}

#[tokio::test]
async fn standalone_workspace_inherits_only_explicit_and_user_skills() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let cwd = cli.path().join("project");
    for (dir, name) in [
        (cli.path(), "parent"),
        (&cwd, "local"),
        (&cli.user_home(), "shared"),
    ] {
        let skills = dir.join(".agents/skills");
        fs::create_dir_all(&skills).unwrap();
        fs::write(
            skills.join(format!("{name}.md")),
            format!("---\ndescription: {name} skill\n---\nBody"),
        )
        .unwrap();
        fs::write(dir.join("AGENTS.md"), format!("{name} guide")).unwrap();
    }
    let args = ["-p", "test", "--cwd", "project"];
    for (extra, inherit_skill, inherit_guide) in [
        (&[][..], false, false),
        (&["--skill", "../.agents/skills/parent.md"][..], true, false),
        (&[][..], true, true),
    ] {
        if inherit_guide {
            fs::create_dir(cli.path().join(".git")).unwrap();
        }
        let (_, req) = capture(&cli, &sock, &[&args[..], extra].concat(), "").await;
        let system = msgs(&req)[0]["content"].as_str().unwrap();
        assert!(system.contains("local guide"));
        assert!(system.contains("local skill"));
        assert!(system.contains("shared skill"));
        assert_eq!(system.contains("parent skill"), inherit_skill);
        assert_eq!(system.contains("parent guide"), inherit_guide);
    }
}

#[tokio::test]
async fn system_prompt_uses_files_literal_addenda_and_discovered_skills() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    fs::write(cli.path().join("agent.txt"), "custom agent").unwrap();
    fs::write(cli.path().join("AGENTS.md"), "keep project names").unwrap();
    for (path, name) in [
        (cli.home().join("skills/home-task/SKILL.md"), "home-task"),
        (
            cli.path().join(".agents/skills/workspace-task/SKILL.md"),
            "workspace-task",
        ),
        (
            cli.user_home().join(".agents/skills/shared-task/SKILL.md"),
            "shared-task",
        ),
        (cli.path().join(".agents/skills/single.md"), "single-file"),
        (
            cli.path().join(".agents/skills/omit/SKILL.md"),
            "ignored-skill",
        ),
        (
            cli.path().join(".agents/skills/deep/keep/SKILL.md"),
            "deep-skill",
        ),
        (cli.path().join(".agents/skills/notes/doc.md"), "nested-doc"),
        (
            cli.path().join(".agents/skills/.hidden/SKILL.md"),
            "hidden-dir",
        ),
        (cli.path().join("extra.md"), "extra-task"),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            format!("---\nname: {name}\ndescription: Run {name}\n---\nPrivate skill body\n"),
        )
        .unwrap();
    }
    for (name, yaml) in [
        (
            "broken",
            "description: Broken metadata\nmetadata: [unfinished",
        ),
        ("number", "description: 123"),
        ("sequence", "[bad, Broken metadata, false]"),
        (
            "duplicate",
            "description: Broken metadata\ndisable-model-invocation: true\ndisable-model-invocation: false",
        ),
    ] {
        fs::write(
            cli.path().join(format!(".agents/skills/{name}.md")),
            format!("---\n{yaml}\n---\n"),
        )
        .unwrap();
    }
    for name in ["lint", "check"] {
        fs::write(
            cli.path().join(format!(".agents/skills/{name}.md")),
            "---\ndescription: Check workspace\n  before release\n---\nRun checks",
        )
        .unwrap();
    }
    fs::write(cli.path().join(".agents/skills/.ignore"), "omit/\n").unwrap();
    let (_, req) = capture(
        &cli,
        &sock,
        &[
            "-p",
            "test",
            "--system-prompt",
            "agent.txt",
            "--append-system-prompt",
            "literal addendum",
            "--skill",
            "extra.md",
            "--skill",
            "missing",
        ],
        "",
    )
    .await;
    let system = msgs(&req)[0]["content"].as_str().unwrap();
    assert!(system.starts_with("custom agent"));
    for fragment in [
        "literal addendum",
        "keep project names",
        "home-task",
        "workspace-task",
        "<name>shared-task</name>",
        "<name>single-file</name>",
        "<name>lint</name>",
        "<name>check</name>",
        "extra-task",
    ] {
        assert!(system.contains(fragment), "{system}");
    }
    assert!(system.contains(cli.path().canonicalize().unwrap().to_str().unwrap()));
    assert!(!system.contains("Private skill body"));
    assert!(!system.contains("Broken metadata"), "{system}");
    assert!(!system.contains("<name>number</name>"), "{system}");
    assert!(
        system.contains("Check workspace before release"),
        "{system}"
    );
    assert!(system.contains("deep-skill") && !system.contains("ignored-skill"));
    assert!(!system.contains("nested-doc") && !system.contains("hidden-dir"));
    let (_, req) = capture(&cli, &sock, &["-p", "test", "--no-tools"], "").await;
    assert!(
        !msgs(&req)[0]["content"]
            .as_str()
            .unwrap()
            .contains("<available_skills>")
    );
    let (_, req) = capture(
        &cli,
        &sock,
        &[
            "-p",
            "test",
            "--system-prompt",
            "literal base",
            "--append-system-prompt",
            "agent.txt",
            "--no-instructions",
            "--no-skills",
        ],
        "",
    )
    .await;
    let system = msgs(&req)[0]["content"].as_str().unwrap();
    let (_, explicit) = capture(
        &cli,
        &sock,
        &["-p", "test", "--no-skills", "--skill", "extra.md"],
        "",
    )
    .await;
    let only = msgs(&explicit)[0]["content"].as_str().unwrap();
    assert!(only.contains("extra-task") && !only.contains("workspace-task"));
    assert!(system.starts_with("literal base"));
    assert!(system.contains("custom agent"));
    for skipped in ["keep project names", "<available_skills>"] {
        assert!(!system.contains(skipped));
    }
}

#[tokio::test]
async fn print_finishes_a_long_tool_loop_in_one_turn() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    fs::write(cli.path().join("file.txt"), "contents").unwrap();
    let server = async {
        for i in 0..65 {
            let events = [
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"id":format!("read{i}"),"function":{"name":"read","arguments":r#"{"path":"file.txt"}"#}}
                ]}}]}),
                json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
            ];
            request(&sock, &events).await;
        }
        request(&sock, &answer("finished", "stop")).await
    };
    let run = async {
        success(
            cli.run(&["-p", "--no-session", "--tools", "read", "read the file"])
                .await,
        )
    };
    let (out, req) = timeout(WAIT, async { tokio::join!(run, server) })
        .await
        .unwrap();
    assert_eq!(out.trim(), "finished");
    let result = msgs(&req).last().unwrap();
    assert_eq!(result["tool_call_id"], "read64");
    assert!(result["content"].as_str().unwrap().contains("contents"));
}

#[tokio::test]
async fn print_timeout_cancels_the_request_and_releases_the_writer() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let args = [
        "-p",
        "first",
        "second",
        "--session",
        "timeout.db",
        "--timeout",
        "2",
        "--json",
    ];
    let server = async {
        let (mut conn, _) = sock.accept().await.unwrap();
        let req = read_request(&mut conn).await;
        assert_eq!(msgs(&req).last().unwrap()["content"], "first");
        assert_eq!(conn.read(&mut [0]).await.unwrap(), 0);
    };
    let (out, ()) = timeout(WAIT, async {
        tokio::join!(invoke(&cli, &args, ""), server)
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("print mode timed out after 2s"));
    let out = String::from_utf8(out.stdout).unwrap();
    assert_eq!(decode(out.lines().last().unwrap())["outcome"], "Stopped");
    let db = ion_session::SqliteJournal::open_existing(cli.path().join("timeout.db")).unwrap();
    let head = ion_session::Journal::head(&db).unwrap();
    assert_eq!(head.next_turn.0, 2);
    assert!(head.active.is_none());
}

#[tokio::test]
async fn paged_read_keeps_tool_progress_and_the_model_window_after_pruning() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let source: String = (0..4000)
        .map(|i| format!("const name = {i:09};\n"))
        .collect();
    fs::write(cli.path().join("large"), &source).unwrap();
    fs::write(cli.path().join("tiny"), "hello\n").unwrap();
    let read = |id: &str, path: &str, offset: usize| {
        let args = json!({"path":path,"offset":offset});
        [
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":id,"function":{"name":"read","arguments":args.to_string()}
            }]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ]
    };
    fn last(req: &Value) -> &str {
        msgs(req).last().unwrap()["content"].as_str().unwrap()
    }
    let server = async {
        request(&sock, &read("a", "large", 1)).await;
        let first = request(&sock, &read("b", "tiny", 1)).await;
        let (header, body) = last(&first).split_once('\n').unwrap();
        let offset = header.split_once("next_line=").unwrap().1.parse().unwrap();
        assert_eq!(body.lines().count() + 1, offset);
        let tiny = request(&sock, &read("c", "large", offset)).await;
        let next = request(&sock, &answer("ok", "stop")).await;
        assert!(next.to_string().len() < ion_session::context::bytes_for_tokens(8192));
        assert!(last(&tiny).ends_with("\nhello\n"), "{}", last(&tiny));
        assert!(msgs(&tiny).iter().any(|m| {
            m["content"]
                .as_str()
                .is_some_and(|s| s.starts_with("[Tool output omitted]"))
        }));
        let (_, tail) = last(&next).split_once('\n').unwrap();
        assert!(!tail.is_empty() && source.starts_with(&format!("{body}{tail}")));
    };
    let args = [
        "-p",
        "--no-session",
        "--tools",
        "read,edit,write",
        "--context-window",
        "8192",
        "read files",
    ];
    let (out, ()) = timeout(WAIT, async {
        tokio::join!(async { success(invoke(&cli, &args, "").await) }, server)
    })
    .await
    .unwrap();
    assert_eq!(out.trim(), "ok");
}

#[tokio::test]
async fn compaction_uses_the_cli_context_window_and_summary_route() {
    let sock = listen().await;
    let cli = Cli::new();
    let url = format!("http://{}/v1", sock.local_addr().unwrap());
    cli.use_local(&url).await;
    success(
        cli.run(&[
            "use",
            "local",
            "summary",
            "--wire",
            "chat",
            "--endpoint",
            &url,
        ])
        .await,
    );
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["compaction"] = json!({
        "hints": true,
        "context_window": 1_000_000,
        "model": "local/test",
        "keep_recent_tokens": 0
    });
    fs::write(path, cfg.to_string()).unwrap();
    for disabled in [false, true] {
        let mut args = vec![
            "-p",
            "alpha",
            "beta",
            "gamma",
            "delta",
            "--no-session",
            "--json",
            "--model",
            "local/test",
            "--context-window",
            "100000",
            "--compaction-model",
            "local/summary",
            "--no-compaction-hints",
        ];
        if disabled {
            args.push("--no-compaction");
        }
        let server = async {
            for i in 0..3 {
                let mut reply = answer("settled", "stop").to_vec();
                if i == 2 {
                    reply.push(usage(90_000, 1, 0, 0));
                }
                let req = request(&sock, &reply).await;
                assert_eq!(req["model"], "test");
                assert_eq!(tools(&req).contains(&"compact"), !disabled);
            }
            if !disabled {
                let req = request(&sock, &answer("retained alpha", "stop")).await;
                assert_eq!(req["model"], "summary");
                assert!(req["tools"].is_null());
                assert!(req["messages"].to_string().contains("alpha"));
            }
            let req = request(&sock, &answer("done", "stop")).await;
            assert_eq!(req["model"], "test");
            assert_eq!(msgs(&req).last().unwrap()["content"], "delta");
            assert_eq!(
                req["messages"].to_string().contains("retained alpha"),
                !disabled
            );
        };
        let (out, ()) = timeout(WAIT, async {
            tokio::join!(invoke(&cli, &args, ""), server)
        })
        .await
        .unwrap();
        assert_eq!(
            success(out)
                .lines()
                .map(decode)
                .any(|row| row["record"]["entry"]["kind"] == "compaction"),
            !disabled
        );
    }
}
