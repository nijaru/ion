use ion_core::{
    Entry, Event, Journal, OperatorCall, Seq, SqliteHistory, SqliteJournal, ToolStatus,
    TurnMachine, WallMs,
};
use ion_runtime::{Runtime, ScriptedProvider};
use ion_wire::{ModelId, ModelRef, ProviderId, Response, StopReason};

use super::{
    sessions::{request, say},
    *,
};

#[tokio::test]
async fn operator_recovery_keeps_the_previous_model_even_without_credentials() {
    let Some(sock) = listen().await else { return };
    for offline in [false, true] {
        let cli = Cli::new();
        let addr = sock.local_addr().unwrap();
        let mut a = route("a", addr);
        let mut b = route("b", addr);
        let home = save(&cli, vec![a.clone()]);
        let model = ModelRef {
            provider: ProviderId("local".into()),
            model: ModelId("a".into()),
        };
        let rt = Runtime::builder(
            ScriptedProvider::new([Response {
                parts: vec![],
                stop: StopReason::EndTurn,
                usage: None,
                response_id: None,
            }]),
            model.clone(),
        )
        .cwd(cli.path())
        .tools(ion_coding::tools())
        .build()
        .unwrap();
        let path = home.sessions().join("operator.db");
        let s = rt.open_or_create(&path).await.unwrap();
        s.prompt("first turn on A").await.unwrap();
        s.close().await.unwrap();
        let mut db = SqliteJournal::open_existing(&path).unwrap();
        let step = TurnMachine::step(
            &db.head().unwrap(),
            None,
            Event::Operator {
                call: OperatorCall {
                    tool: "bash".into(),
                    args: json!({"command":"printf x >> effects"}),
                    include_in_context: false,
                },
                authority: rt.profile().authority(),
                wall_ms: WallMs(2),
            },
        )
        .unwrap();
        db.commit(step.plan.unwrap()).unwrap();
        drop(db);
        // The command took effect, but its observation never reached the WAL.
        let marker = cli.path().join("effects");
        fs::write(&marker, "x").unwrap();
        if offline {
            a.api_key_env = Some("ION_MISSING_FIXTURE_CRED".into());
            b.api_key_env = Some("ION_MISSING_DEFAULT_CRED".into());
        }
        save(&cli, vec![b.clone(), a.clone()]);
        let mut cmd = cli.cmd(["--session", path.to_str().unwrap(), "--recover-turn", "-p"]);
        if offline {
            success(run(&mut cmd).await);
        } else {
            let (out, ()) = tokio::join!(run(cmd.arg("next prompt")), async {
                let (mut conn, req) = request(&sock).await;
                assert_eq!(req["model"], "a");
                say(&mut conn, "still A").await;
            });
            assert!(success(out).contains("still A"));
        }
        let h = SqliteHistory::open(&path).unwrap();
        assert!(h.unfinished_turn().unwrap().is_none());
        assert_eq!(h.reopen_state().unwrap().model, Some(model));
        assert_eq!(
            h.page(Seq(0), 64)
                .unwrap()
                .iter()
                .filter(|r| matches!(
                    r.entry,
                    Entry::ToolResult {
                        status: ToolStatus::Unknown,
                        ..
                    }
                ))
                .count(),
            1
        );
        assert_eq!(fs::read_to_string(marker).unwrap(), "x");
        let rev = h.rev().unwrap();
        if offline {
            let out = cli
                .run(&["--session", path.to_str().unwrap(), "-p", "next"])
                .await;
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("ION_MISSING_FIXTURE_CRED"));
            a.api_key_env = None;
            save(&cli, vec![b, a]);
        }
        success(
            cli.run(&["--session", path.to_str().unwrap(), "--recover-turn", "-p"])
                .await,
        );
        assert_eq!(h.rev().unwrap(), rev);
    }
}

#[tokio::test]
async fn paused_mcp_catalog_is_restored_only_on_explicit_recovery() {
    let Some(sock) = listen().await else { return };
    let cli = Cli::new();
    let home = save(&cli, vec![route("a", sock.local_addr().unwrap())]);
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    let server = r#"
import json, sys
with open('starts', 'a') as f: f.write('x')
for line in sys.stdin:
    msg = json.loads(line)
    if msg['method'] == 'initialize':
        with open('schema') as f: schema = json.load(f)
        result = {'protocolVersion':'2025-03-26','capabilities':{'tools':{}},'serverInfo':{'name':'demo','version':'1'}}
    elif msg['method'] == 'notifications/initialized': continue
    elif msg['method'] == 'tools/list':
        result = {'tools':[{'name':'echo','description':'fixture','inputSchema':schema}]}
    else: raise AssertionError(msg['method'])
    print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':result}), flush=True)
"#;
    fs::write(
        home.path().join("mcp.json"),
        json!({"servers":{"demo":{"command":python,"args":["-u","-c",server],"cwd":cli.path()}}})
            .to_string(),
    )
    .unwrap();
    let schema = cli.path().join("schema");
    let good = r#"{"type":"object"}"#;
    fs::write(&schema, good).unwrap();
    let path = home.sessions().join("paused.db");
    let file = path.to_str().unwrap();
    let mut child = cli
        .cmd(["--session", file, "-p", "discover fixture"])
        .spawn()
        .unwrap();
    const ECHO: &str = "mcp__demo__echo";
    timeout(WAIT, async {
        extensions::call(&sock, "mcp_search", json!({})).await;
        extensions::call(&sock, "mcp_activate", json!({"tools":[ECHO]})).await;
    })
    .await
    .unwrap();
    let (pending, req) = request(&sock).await;
    assert!(req["tools"].to_string().contains(ECHO));
    child.kill().await.unwrap();
    drop(pending);
    fs::remove_file(&schema).unwrap();
    let h = SqliteHistory::open(&path).unwrap();
    let rev = h.rev().unwrap();
    let starts = || fs::read_to_string(cli.path().join("starts")).unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--session", file]));
    tty.reply_cursor().await;
    tty.until("/recover").await;
    tty.send("\x0f").await;
    tty.until("History").await;
    assert_eq!(h.rev().unwrap(), rev);
    assert_eq!(starts(), "x");
    tty.send("\x1b[27u").await;
    tty.until("\x1b[?1049l").await;
    tty.send("/recover\r").await;
    tty.until("disconnected before replying").await;
    assert_eq!(starts(), "xx");
    assert_eq!(h.rev().unwrap(), rev);
    fs::write(&schema, r#"{"type":"object","additionalProperties":false}"#).unwrap();
    tty.send("/recover\r").await;
    tty.until("Resume refused: authority mismatch").await;
    assert_eq!(starts(), "xxx");
    assert_eq!(h.rev().unwrap(), rev);
    tty.send("/quit\r").await;
    tty.done().await;
    fs::write(&schema, good).unwrap();
    let args = ["--session", file, "--recover-turn", "-p"];
    let (out, ()) = tokio::join!(cli.run(&args), async {
        let (mut conn, req) = request(&sock).await;
        assert!(req["tools"].to_string().contains(ECHO));
        say(&mut conn, "recovered").await;
    });
    assert_eq!(success(out), "recovered\n");
    assert_eq!(starts(), "xxxx");
    assert!(h.unfinished_turn().unwrap().is_none());
}
