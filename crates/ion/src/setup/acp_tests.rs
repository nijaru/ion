#![allow(clippy::unwrap_used)]

use clap::Parser;
use ion_agent::{ContentPart, Response, ScriptedProvider, StopReason};
use ion_ai::{ModelId, ProviderId};
use rustix::{
    io::Errno,
    process::{Pid, test_kill_process},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    time::timeout,
};

use super::*;

async fn request(
    rx: &mut (impl AsyncBufRead + Unpin),
    tx: &mut (impl AsyncWrite + Unpin),
    id: u32,
    method: &str,
    params: Value,
) -> Value {
    let buf = format!(
        "{}\n",
        json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
    );
    tx.write_all(buf.as_bytes()).await.unwrap();
    loop {
        let mut line = String::new();
        assert_ne!(rx.read_line(&mut line).await.unwrap(), 0);
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg["id"] == id {
            assert!(msg.get("error").is_none(), "{msg}");
            return msg["result"].clone();
        }
        assert_eq!(msg["method"], "session/update");
    }
}

#[tokio::test]
async fn acp_keeps_both_mcp_processes_until_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let cli = Cli::parse_from(["ion", "--no-session", "acp"]);
    let python = env::split_paths(&env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    let server = r#"
import json, os, sys
with open("pids", "a") as f:
    print(os.getpid(), file=f)
for line in sys.stdin:
    msg = json.loads(line)
    method = msg["method"]
    if method == "initialize":
        result = {"protocolVersion": "2025-03-26"}
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        result = {"tools": []}
    else:
        raise AssertionError(method)
    print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":result}), flush=True)
"#;
    let p = ScriptedProvider::new((0..2).flat_map(|i| {
        [
            Response {
                parts: vec![ContentPart::ToolCall {
                    id: format!("search-{i}"),
                    name: "mcp_search".into(),
                    args: json!({}),
                    replay: None,
                }],
                stop: StopReason::ToolUse,
                usage: None,
                response_id: None,
            },
            Response {
                parts: vec![ContentPart::Text("done".into())],
                stop: StopReason::EndTurn,
                usage: None,
                response_id: None,
            },
        ]
    }));
    let setup = Setup {
        home: IonHome::new(dir.path().into()),
        backend: ExecutionBackend::Model(Arc::new(p)),
        search: Default::default(),
        model: ModelRef {
            provider: ProviderId("script".into()),
            model: ModelId("test".into()),
        },
        temporary_model: false,
        cfg: Arc::new(Config::default()),
        opts: Options::new(&cli, Default::default()),
        env: ChildEnv::default(),
        worktrees: Default::default(),
        mcp_cfg: McpConfig::from_json(
            &serde_json::to_vec(&json!({"servers":{"demo":{
                "command":python, "args":["-u","-c",server], "cwd":dir.path()
            }}}))
            .unwrap(),
        )
        .unwrap(),
    };
    let (front, back) = tokio::io::duplex(8192);
    let (rx, tx) = tokio::io::split(back);
    let task = tokio::spawn(ion_proto::acp::serve(
        acp_factory(None, None, move |_| Ok(setup.clone())),
        BufReader::new(rx),
        tx,
    ));
    let (rx, mut tx) = tokio::io::split(front);
    let mut rx = BufReader::new(rx);
    let pids = || {
        std::fs::read_to_string(dir.path().join("pids"))
            .unwrap()
            .lines()
            .map(|s| Pid::from_raw(s.parse().unwrap()).unwrap())
            .collect::<Vec<_>>()
    };

    timeout(std::time::Duration::from_secs(10), async {
        request(
            &mut rx,
            &mut tx,
            1,
            "initialize",
            json!({"protocolVersion":1}),
        )
        .await;
        let mut prev = None;
        for i in [2, 4] {
            let res = request(
                &mut rx,
                &mut tx,
                i,
                "session/new",
                json!({"cwd":dir.path()}),
            )
            .await;
            if let Some(pid) = prev {
                assert_eq!(test_kill_process(pid), Ok(()));
            }
            let res = request(
                &mut rx,
                &mut tx,
                i + 1,
                "session/prompt",
                json!({
                    "sessionId":res["sessionId"], "prompt":[{"type":"text","text":"find tools"}]
                }),
            )
            .await;
            assert_eq!(res["stopReason"], "end_turn");
            let pids = pids();
            assert_eq!(pids.len(), (i / 2) as usize);
            let pid = *pids.last().unwrap();
            assert_ne!(Some(pid), prev);
            assert_eq!(test_kill_process(pid), Ok(()));
            prev = Some(pid);
        }
        tx.shutdown().await.unwrap();
        task.await.unwrap().unwrap();
        for pid in pids() {
            assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
        }
    })
    .await
    .unwrap();
}
