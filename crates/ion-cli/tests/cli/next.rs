use super::*;

pub(super) fn cmd(cli: &Cli, sock: &TcpListener) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ion-next"));
    cmd.current_dir(cli.path())
        .env_clear()
        .env("HOME", cli.user_home())
        .env("PATH", "/bin:/usr/bin")
        .args([
            "--endpoint",
            &format!("http://{}/v1", sock.local_addr().unwrap()),
        ])
        .kill_on_drop(true);
    cmd
}

fn tool(name: &str, args: Value) -> [Value; 2] {
    [
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":name,"arguments":args.to_string()}}]}}]}),
        json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
    ]
}
pub(super) fn done(text: &str) -> [Value; 2] {
    [
        json!({"choices":[{"index":0,"delta":{"content":text}}]}),
        json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
    ]
}

#[tokio::test]
async fn next_writes_once_and_returns_a_durable_receipt_on_retry() {
    let Some(sock) = listen().await else {
        return;
    };
    let cli = Cli::new();
    let args = [
        "--session",
        "test.db",
        "--key",
        "example",
        "--json",
        "write a file",
    ];
    let mut command = cmd(&cli, &sock);
    let server = async {
        request(
            &sock,
            &tool("write", json!({"path":"a.txt","content":"test"})),
        )
        .await;
        let req = request(&sock, &done("written")).await;
        assert_eq!(
            fs::read_to_string(cli.path().join("a.txt")).unwrap(),
            "test"
        );
        req
    };
    let (out, req) = timeout(WAIT, async {
        tokio::join!(run(command.args(args)), server)
    })
    .await
    .unwrap();
    let rows: Vec<_> = success(out).lines().map(decode).collect();
    assert_eq!(rows.last().unwrap()["type"], "finished");
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["role"],
        "tool"
    );
    let committed: Vec<_> = rows.iter().filter(|r| r["type"] == "committed").collect();
    for (i, row) in committed.iter().enumerate() {
        assert_eq!(row["record"]["seq"], i + 1);
    }
    assert_eq!(
        committed.last().unwrap()["record"]["entry"]["kind"],
        "turn_ended"
    );
    fs::write(cli.path().join("a.txt"), "user change").unwrap();
    let retry = decode(&success(run(cmd(&cli, &sock).args(args)).await));
    assert_eq!(retry["type"], "existing");
    assert_eq!(retry["outcome"], "Completed");
    assert_eq!(retry["session_needs_recovery"], false);
    assert_eq!(
        fs::read_to_string(cli.path().join("a.txt")).unwrap(),
        "user change"
    );
}

#[tokio::test]
async fn next_only_recovers_an_interrupted_summary_when_explicitly_requested() {
    let Some(sock) = listen().await else {
        return;
    };
    let cli = Cli::new();
    let args = [
        "--session",
        "cut.db",
        "--key",
        "task",
        "--json",
        "finish work",
    ];
    let mut child = cmd(&cli, &sock)
        .args(args)
        .stdout(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    timeout(WAIT, async {
        request(
            &sock,
            &tool("compact", json!({"continue_after_compaction":true})),
        )
        .await;
        let (mut conn, _) = sock.accept().await.unwrap();
        let req = read_request(&mut conn).await;
        assert!(
            req["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("Summarize")
        );
        child.kill().await.unwrap();
    })
    .await
    .unwrap();
    let retry = decode(&success(run(cmd(&cli, &sock).args(args)).await));
    assert_eq!(retry["type"], "existing");
    assert_eq!(retry["turn"], 1);
    assert_eq!(retry["outcome"], "Completed");
    assert_eq!(retry["session_needs_recovery"], true);
    let refused = run(cmd(&cli, &sock).args(["--session", "cut.db", "new work"])).await;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("paused"));
    let mut command = cmd(&cli, &sock);
    let events = done("recovered");
    let (out, req) = timeout(WAIT, async {
        tokio::join!(
            run(command.args(["--session", "cut.db", "--recover-turn"])),
            request(&sock, &events)
        )
    })
    .await
    .unwrap();
    assert_eq!(success(out), "recovered\n");
    assert!(req["messages"].to_string().contains("finish work"));
}
