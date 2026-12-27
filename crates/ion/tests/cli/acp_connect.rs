use rustix::{
    io::Errno,
    process::{Pid, Signal, kill_process, test_kill_process},
};
use tokio::net::{TcpListener, TcpStream};

use super::{
    loopback::{listen, read_request, request},
    *,
};

const ION: &str = env!("CARGO_BIN_EXE_ion");

async fn setup(peer: &Cli, sock: &TcpListener) {
    peer.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
}

fn connect(cli: &Cli, peer: &Cli, opts: &[&str], peer_opts: &[&str]) -> Command {
    let mut cmd = cli.cmd(["acp", "connect"]);
    cmd.args(opts)
        .args(["--", "env"])
        .arg(format!("ION_HOME={}", peer.home().display()))
        .args([ION, "acp"])
        .args(peer_opts);
    cmd
}

fn delta(text: &str) -> Value {
    json!({"choices":[{"index":0,"delta":{"content":text}}]})
}

fn stop() -> Value {
    json!({"choices":[{"index":0,"finish_reason":"stop"}]})
}

fn messages(req: &Value) -> &[Value] {
    req["messages"].as_array().unwrap()
}

async fn gated(sock: &TcpListener, text: &str) -> TcpStream {
    timeout(WAIT, async {
        let (mut conn, _) = sock.accept().await.unwrap();
        read_request(&mut conn).await;
        let frame = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {}\n\n",
            delta(text),
        );
        conn.write_all(frame.as_bytes()).await.unwrap();
        conn
    }).await.unwrap()
}

async fn next(rx: &mut BufReader<ChildStdout>) -> Value {
    let mut line = String::new();
    assert_ne!(
        timeout(WAIT, rx.read_line(&mut line))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    decode(&line)
}

#[tokio::test]
async fn program_resume_token_is_stripped_before_noninteractive_children() {
    for token in ["dummy-token-replace-me", "invalid token fixture!"] {
        let cli = Cli::new();
        let peer = r#"test -z "${OSC7577_TOKEN+x}" && : > stripped"#;
        let out = run(cli
            .cmd([
                "acp",
                "connect",
                "--list-options",
                "--",
                "/bin/sh",
                "-c",
                peer,
            ])
            .env("OSC7577_TOKEN", token))
        .await;
        assert!(cli.path().join("stripped").is_file());
        for bytes in [out.stdout, out.stderr] {
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains(token) && !text.contains("\x1b]7577;"));
        }
    }
}

#[tokio::test]
async fn peer_selects_model_before_dependent_thinking_level() {
    let cli = Cli::new();
    // The second model adds a select option that wasn't present at session/new.
    let peer = r#"
        test "$*" = "acp --stdio" || exit 91
        : > requests
        reply() {
            IFS= read -r request || exit 0
            printf '%s\n' "$request" >> requests
            printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
        }
        reply 0 '{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}'
        reply 1 '{"sessionId":"s","configOptions":[{"id":"model","type":"select","currentValue":"one","options":[{"group":"g","options":[{"value":"one"},{"value":"two"}]}]}]}'
        reply 2 '{"configOptions":[{"id":"model","type":"select","currentValue":"two"},{"id":"thought_level","type":"select","currentValue":"low","options":[{"value":"low"},{"value":"high"}]}]}'
        reply 3 '{"configOptions":[{"id":"model","type":"select","currentValue":"two"},{"id":"thought_level","type":"select","currentValue":"high"}]}'
        reply 4 '{"stopReason":"end_turn"}'
        IFS= read -r unexpected && exit 92
        exit 0
    "#;
    let command = |flags: &[&str]| {
        let mut cmd = cli.cmd(["acp", "connect"]);
        cmd.args(flags)
            .args(["--", "/bin/sh", "-c", peer, "agent", "acp", "--stdio"]);
        cmd
    };
    let requests = || {
        fs::read_to_string(cli.path().join("requests"))
            .unwrap()
            .lines()
            .map(decode)
            .collect::<Vec<_>>()
    };
    let output = success(run(&mut command(&["--list-options", "--set", "model=two"])).await);
    assert_eq!(decode(&output)["config_options"][1]["id"], "thought_level");
    assert_eq!(requests().len(), 3);
    for session in [&[][..], &["--session-id", "s"]] {
        let mut flags = vec![
            "--set",
            "model=two",
            "--set",
            "thought_level=high",
            "--prompt",
            "work",
            "--json",
        ];
        flags.extend(session);
        let output = success(run(&mut command(&flags)).await);
        assert_eq!(
            decode(output.lines().last().unwrap())["stop_reason"],
            "end_turn"
        );
        let calls = requests();
        assert_eq!(
            calls[1]["method"],
            if session.is_empty() {
                "session/new"
            } else {
                "session/load"
            }
        );
        for (req, key, value) in [
            (&calls[2], "model", "two"),
            (&calls[3], "thought_level", "high"),
        ] {
            assert_eq!(req["method"], "session/set_config_option");
            assert_eq!(
                req["params"],
                json!({"sessionId":"s","configId":key,"value":value})
            );
        }
        assert_eq!(calls[4]["method"], "session/prompt");
    }
    let out = run(&mut command(&[
        "--set",
        "model=two",
        "--set",
        "thought_level=max",
        "--prompt",
        "not sent",
    ]))
    .await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not offer"));
    assert_eq!(requests().len(), 3);
}

#[tokio::test]
async fn attaches_images_only_to_the_first_prompt() {
    let sock = listen().await;
    let cli = Cli::new();
    let peer = Cli::new();
    setup(&peer, &sock).await;
    use base64::{Engine, engine::general_purpose::STANDARD};
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
    const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgICAgMCAgIDAwMDBAYEBAQEBAgGBgUGCQgKCgkICQkKDA8MCgsOCwkJDRENDg8QEBEQCgwSExIQEw8QEBD/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AVN//2Q==";
    const WEBP: &str = "UklGRiQAAABXRUJQVlA4IBgAAAAwAQCdASoBAAEAAgA0JaQAA3AA/vuUAAA=";
    for (name, data) in [
        ("a.png", PNG),
        ("b.gif", GIF),
        ("c.jpg", JPEG),
        ("d.webp", WEBP),
    ] {
        fs::write(cli.path().join(name), STANDARD.decode(data).unwrap()).unwrap();
    }
    let serve = tokio::spawn(async move {
        let req = request(&sock, &[delta("seen"), stop()]).await;
        assert_eq!(
            messages(&req).last().unwrap()["content"],
            json!([
                {"type":"text", "text":"look"},
                {"type":"image_url", "image_url":{"url":format!("data:image/png;base64,{PNG}")}},
                {"type":"image_url", "image_url":{"url":format!("data:image/gif;base64,{GIF}")}},
                {"type":"image_url", "image_url":{"url":format!("data:image/jpeg;base64,{JPEG}")}},
                {"type":"image_url", "image_url":{"url":format!("data:image/webp;base64,{WEBP}")}}
            ])
        );
        let req = request(&sock, &[delta("done"), stop()]).await;
        assert_eq!(messages(&req).last().unwrap()["content"], "next");
    });
    let mut cmd = connect(
        &cli,
        &peer,
        &[
            "--image", "a.png", "--image", "b.gif", "--image", "c.jpg", "--image", "d.webp",
            "--prompt", "look", "--prompt", "next",
        ],
        &["--no-session"],
    );
    assert_eq!(success(run(&mut cmd).await), "seen\ndone\n");
    timeout(WAIT, serve).await.unwrap().unwrap();
}

#[tokio::test]
async fn rejects_combined_prompt_before_spawn() {
    let cli = Cli::new();
    use base64::{Engine, engine::general_purpose::STANDARD};
    let mut image = STANDARD
        .decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")
        .unwrap();
    image.resize(2 * 1024 * 1024, 0);
    fs::write(cli.path().join("image.gif"), image).unwrap();
    let mut child = cli
        .cmd([
            "acp",
            "connect",
            "--image",
            "image.gif",
            "--",
            "missing-peer",
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // JSON escaping doubles the text; each block alone still fits.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&vec![b'"'; 800 * 1024])
        .await
        .unwrap();
    let out = child.wait_with_output().await.unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("frame exceeds the byte limit"), "{err}");
}

#[tokio::test]
async fn rejects_unsupported_and_oversized_images_before_spawn() {
    let cli = Cli::new();
    let path = cli.path().join("image.png");
    for (bytes, expected) in [
        (b"not an image".as_slice(), "unsupported image format"),
        (b"GIF87a", "unsupported image format"),
        (b"\x89PNG\r\n\x1a\n", "unsupported image format"),
        (b"\xff\xd8\xff\xd9", "unsupported image format"),
        (b"RIFF\x04\0\0\0WEBP", "unsupported image format"),
        (b"GIF89a", "exceeds 2 MiB"),
    ] {
        fs::write(&path, bytes).unwrap();
        if bytes == b"GIF89a" {
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_len(2 * 1024 * 1024 + 1)
                .unwrap();
        }
        let out = cli
            .run(&[
                "acp",
                "connect",
                "--image",
                "image.png",
                "--",
                "missing-peer",
            ])
            .await;
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(expected), "{err}");
    }
}

#[tokio::test]
async fn plain_tool_and_sequential_prompts_without_local_config() {
    let sock = listen().await;
    let cli = Cli::new();
    let peer = Cli::new();
    setup(&peer, &sock).await;
    fs::create_dir(cli.home()).unwrap();
    fs::create_dir(cli.path().join("work")).unwrap();
    let serve = tokio::spawn(async move {
        let args = json!({"path":"answer.txt","content":"written by peer"});
        let req = request(&sock, &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_1","function":{"name":"write","arguments":args.to_string()}}
            ]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ]).await;
        assert_eq!(
            messages(&req).last().unwrap()["content"],
            "piped input\n\nfirst"
        );
        let req = request(&sock, &[delta("wrote"), stop()]).await;
        let tool = messages(&req).last().unwrap();
        assert_eq!(tool["role"], "tool");
        assert!(tool["content"].as_str().unwrap().contains("Wrote"));
        let req = request(&sock, &[delta("next"), stop()]).await;
        assert_eq!(messages(&req).last().unwrap()["content"], "second");
        let req = request(&sock, &[delta("stdin"), stop()]).await;
        assert_eq!(messages(&req).last().unwrap()["content"], "only stdin");
    });
    for (opts, input, answer) in [
        (
            &["--cwd", "work", "--prompt", "first", "--prompt", "second"][..],
            "piped input\n",
            "wrote\nnext\n",
        ),
        (&[][..], "only stdin\n", "stdin\n"),
    ] {
        let mut child = connect(&cli, &peer, opts, &["--no-session"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut tx = child.stdin.take().unwrap();
        tx.write_all(input.as_bytes()).await.unwrap();
        drop(tx);
        let out = timeout(WAIT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(success(out), answer);
    }
    timeout(WAIT, serve).await.unwrap().unwrap();
    assert_eq!(
        fs::read_to_string(cli.path().join("work/answer.txt")).unwrap(),
        "written by peer"
    );
    assert_eq!(fs::read_dir(cli.home()).unwrap().count(), 0);
}

#[tokio::test]
async fn json_streams_before_settlement_and_loads_a_saved_session() {
    let sock = listen().await;
    let cli = Cli::new();
    let peer = Cli::new();
    setup(&peer, &sock).await;
    let mut child = connect(&cli, &peer, &["--json", "--prompt", "first"], &[])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rx = BufReader::new(child.stdout.take().unwrap());
    let args = json!({"path":"note.txt","content":"hello"});
    let _req = request(
        &sock,
        &[
            delta("working"),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_1","function":{"name":"write","arguments":args.to_string()}}
            ]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ],
    )
    .await;
    let mut conn = gated(&sock, "reply").await;
    let init = next(&mut rx).await;
    assert_eq!(init["type"], "initialized");
    assert_eq!(init["agent"]["name"], "ion");
    assert_eq!(init["agent"]["load_session"], true);
    let session = next(&mut rx).await;
    assert_eq!(session["type"], "session");
    let id = session["session_id"].as_str().unwrap();
    // Committed step 1 streams before step 2 settles the turn.
    assert_eq!(
        next(&mut rx).await,
        json!({
            "type":"update", "session_id":id,
            "update":{"kind":"agent_message_chunk","data":"working"},
        })
    );
    let tc = next(&mut rx).await;
    assert_eq!(tc["update"]["kind"], "tool_call");
    assert_eq!(tc["update"]["data"]["raw"]["title"], "write");
    let running = next(&mut rx).await;
    assert_eq!(running["update"]["kind"], "tool_call_update");
    assert_eq!(running["update"]["data"]["status"], "in_progress");
    let done_tool = next(&mut rx).await;
    assert_eq!(done_tool["update"]["kind"], "tool_call_update");
    assert_eq!(done_tool["update"]["data"]["status"], "completed");
    let tail = format!("data: {}\n\ndata: [DONE]\n\n", stop());
    conn.write_all(tail.as_bytes()).await.unwrap();
    drop(conn);
    assert_eq!(
        next(&mut rx).await,
        json!({
            "type":"update", "session_id":id,
            "update":{"kind":"agent_message_chunk","data":"reply"},
        })
    );
    assert_eq!(
        next(&mut rx).await,
        json!({"type":"done","session_id":id,"stop_reason":"end_turn"})
    );
    success(
        timeout(WAIT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap(),
    );

    let serve = tokio::spawn(async move {
        let req = request(&sock, &[delta("after load"), stop()]).await;
        assert_eq!(messages(&req)[1]["content"], "first");
        assert!(messages(&req).iter().any(|m| m["content"] == "reply"));
        assert_eq!(messages(&req).last().unwrap()["content"], "second");
        let req = request(&sock, &[delta("plain reply"), stop()]).await;
        assert_eq!(messages(&req).last().unwrap()["content"], "third");
    });
    let out = success(
        run(&mut connect(
            &cli,
            &peer,
            &["--session-id", id, "--prompt", "second", "--json"],
            &[],
        ))
        .await,
    );
    let events: Vec<_> = out.lines().map(decode).collect();
    assert_eq!(events[0]["type"], "initialized");
    let n = events.iter().position(|e| e["type"] == "session").unwrap();
    assert_eq!(events[n]["session_id"], id);
    for (kind, text) in [
        ("user_message_chunk", "first"),
        ("agent_message_chunk", "working"),
        ("agent_message_chunk", "reply"),
    ] {
        assert!(events[1..n].contains(
            &json!({"type":"update", "session_id":id, "update":{"kind":kind, "data":text}})
        ));
    }
    assert!(events[n+1..].contains(&json!({"type":"update", "session_id":id, "update":{"kind":"agent_message_chunk", "data":"after load"}})));
    assert_eq!(
        events.last().unwrap(),
        &json!({"type":"done", "session_id":id, "stop_reason":"end_turn"})
    );
    assert_eq!(
        success(
            run(&mut connect(
                &cli,
                &peer,
                &["--session-id", id, "--prompt", "third"],
                &[]
            ))
            .await
        ),
        "plain reply\n"
    );
    timeout(WAIT, serve).await.unwrap().unwrap();

    let out = run(&mut connect(
        &cli,
        &peer,
        &["--session-id", id, "--prompt", "not sent"],
        &["--no-session"],
    ))
    .await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not advertise loadSession"));
    assert!(!cli.home().exists());
}

#[tokio::test]
async fn sigterm_cancels_an_inflight_turn_and_reaps_peer() {
    let sock = listen().await;
    let cli = Cli::new();
    let peer = Cli::new();
    setup(&peer, &sock).await;
    fs::create_dir(cli.path().join("work")).unwrap();
    let mut child = cli
        .cmd([
            "acp",
            "connect",
            "--json",
            "--cwd",
            "work",
            "--prompt",
            "stop me",
            "--prompt",
            "not admitted",
            "--",
            "/bin/sh",
            "-c",
            "printf '%s' \"$$\" > peer.pid; ION_HOME=$1; export ION_HOME; exec \"$2\" acp",
            "peer",
            peer.home().to_str().unwrap(),
            ION,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rx = BufReader::new(child.stdout.take().unwrap());
    let _conn = gated(&sock, "partial").await;
    let pid = fs::read_to_string(cli.path().join("work/peer.pid")).unwrap();
    let pid = Pid::from_raw(pid.parse().unwrap()).unwrap();
    test_kill_process(pid).unwrap();
    assert_eq!(next(&mut rx).await["type"], "initialized");
    let session = next(&mut rx).await;
    let id = session["session_id"].as_str().unwrap();
    kill_process(
        Pid::from_raw(child.id().unwrap().try_into().unwrap()).unwrap(),
        Signal::TERM,
    )
    .unwrap();
    // An ACP reply proves cancellation settled before the client closed the transport.
    assert_eq!(
        next(&mut rx).await,
        json!({"type":"done","session_id":id,"stop_reason":"cancelled"})
    );
    let out = timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.status.code(), Some(143));
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
    let db = peer.home().join("sessions").join(id).join("journal.db");
    let journal = decode(&success(
        peer.run(&["inspect", db.to_str().unwrap(), "--json"]).await,
    ));
    assert_eq!(journal["turns"], 1);
    assert_eq!(
        journal["entries"].as_array().unwrap().last().unwrap()["entry"]["outcome"],
        "Stopped"
    );
}

#[tokio::test]
async fn non_end_turn_stop_reason_fails_and_stops_batch() {
    let sock = listen().await;
    let cli = Cli::new();
    let peer = Cli::new();
    setup(&peer, &sock).await;
    let serve = tokio::spawn(async move {
        let req = request(
            &sock,
            &[
                delta("truncated"),
                json!({"choices":[{"index":0,"finish_reason":"length"}]}),
            ],
        )
        .await;
        assert_eq!(messages(&req).last().unwrap()["content"], "first");
    });
    let out = run(&mut connect(
        &cli,
        &peer,
        &["--json", "--prompt", "first", "--prompt", "must not run"],
        &["--no-session"],
    ))
    .await;
    timeout(WAIT, serve).await.unwrap().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("ACP prompt stopped with max_tokens"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events: Vec<_> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(decode)
        .collect();
    assert_eq!(events.last().unwrap()["type"], "done");
    assert_eq!(events.last().unwrap()["stop_reason"], "max_tokens");
}

#[tokio::test]
async fn validates_connect_before_spawning_and_preserves_server_flags() {
    let cli = Cli::new();
    for opts in [
        &["--model", "local/test"][..],
        &["--session", "local.db"],
        &["--no-session"],
        &["--continue"],
        &["--resume"],
        &["--recover-turn"],
        &["--read-only"],
        &["--no-instructions"],
        &["--thinking", "low"],
        &["--no-tools"],
    ] {
        let mut args = vec!["acp", "connect", "--prompt", "hi"];
        args.extend(opts);
        args.extend(["--", "missing-peer", "--flag"]);
        let out = cli.run(&args).await;
        assert_eq!(out.status.code(), Some(2), "{opts:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(opts[0]) && err.contains("cannot be used with ion acp connect"),
            "{err}"
        );
    }
    for (opts, expected) in [
        (&[][..], "non-empty prompt"),
        (&["--prompt", "   "][..], "non-empty prompt"),
        (&["--prompt", "hi", "--timeout", "0"][..], "--timeout"),
        (
            &["--prompt", "hi", "--timeout", "4294967296"][..],
            "--timeout",
        ),
    ] {
        let mut args = vec!["acp", "connect"];
        args.extend(opts);
        args.extend(["--", "missing-peer", "--flag"]);
        let out = cli.run(&args).await;
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains(expected));
    }
    let out = cli.run(&["acp", "--json"]).await;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--json applies"));
    success(cli.run(&["acp", "--no-session"]).await);
}

#[tokio::test]
async fn timeout_includes_waiting_for_stdin() {
    let cli = Cli::new();
    let mut child = cli
        .cmd(["acp", "connect", "--timeout", "1", "--", "missing-peer"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _open = child.stdin.take().unwrap();
    let out = timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("ACP connect timed out after 1s"));
}
