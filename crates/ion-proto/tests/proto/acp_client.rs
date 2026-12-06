use ion_proto::{
    ProtoError,
    acp::{
        self, SessionFactory,
        client::{AcpClient, PromptBlock, SessionUpdate, TransportConfig},
    },
};
use ion_runtime::{ToolError, ToolOutput, fn_tool};
use tokio_util::sync::CancellationToken;

use super::*;

#[path = "acp_client_peer.rs"]
mod peer;
#[cfg(unix)]
#[path = "acp_client_process.rs"]
mod process;

fn connect(cfg: TransportConfig, cap: usize) -> (AcpClient, Client) {
    let (a, b) = duplex(cap);
    let (rx, tx) = split(a);
    let (input, output) = split(b);
    (
        AcpClient::connect(rx, tx, cfg),
        Client {
            rx: BufReader::new(input),
            tx: output,
            buf: Vec::new(),
        },
    )
}

fn text(s: &str) -> Vec<PromptBlock> {
    vec![PromptBlock::Text(s.into())]
}

fn server(rt: &Runtime, dir: &Dir) -> (AcpClient, JoinHandle<Result<(), ProtoError>>) {
    let (client, peer) = connect(
        TransportConfig {
            request_timeout: DEADLINE,
            ..TransportConfig::default()
        },
        1024,
    );
    let task = tokio::spawn(acp::serve_until(
        SessionFactory::new(rt.clone(), dir.0.join("sessions")),
        peer.rx,
        peer.tx,
        std::future::pending(),
    ));
    (client, task)
}

#[tokio::test]
async fn self_interop_streams_tools_settles_cancel_replays_and_checks_capacity() {
    timeout(DEADLINE, async {
        let releases = Arc::new(Semaphore::new(0));
        let calls = Arc::new(Semaphore::new(0));
        let count = AtomicUsize::new(0);
        let tool = fn_tool(spec(), {
            let (releases, calls) = (releases.clone(), calls.clone());
            move |_: Value, ctx: ion_runtime::ToolContext| {
                let n = count.fetch_add(1, Ordering::Relaxed);
                let (releases, calls) = (releases.clone(), calls.clone());
                async move {
                    calls.add_permits(1);
                    if n == 0 {
                        releases.acquire().await.unwrap().forget();
                        Ok(ToolOutput { model_view: "tool result".into(), ..ToolOutput::default() })
                    } else {
                        ctx.cancel.cancelled().await;
                        Err(ToolError::Cancelled)
                    }
                }
            }
        });
        let rt = Runtime::builder(ScriptedProvider::new([
            response(StopReason::ToolUse, vec![ContentPart::Text("working".into()), call("first")]),
            say("done"),
            response(StopReason::ToolUse, vec![call("second")]),
        ]), model()).tools(vec![Arc::new(tool)]).build().unwrap();
        let dir = Dir::new();
        let (client, task) = server(&rt, &dir);
        let info = client.initialize().await.unwrap();
        assert_eq!(info.protocol_version, 1);
        assert_eq!(info.name.as_deref(), Some("ion"));
        assert_eq!(info.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
        assert!(info.load_session && info.prompt_image);
        assert!(info.auth_methods.is_empty());
        let id = client.new_session(&dir.0).await.unwrap();
        let mut seen = Vec::new();
        let out = client.prompt(&id, text("do work"), CancellationToken::new(), |update| {
            if matches!(&update, SessionUpdate::ToolCall {..}) {
                releases.add_permits(1);
            }
            seen.push(update);
        }).await.unwrap();
        assert_eq!(out.stop_reason, "end_turn");
        let text_seen: String = seen.iter().filter_map(|update| match update {
            SessionUpdate::AgentMessageChunk(s) => Some(s.as_str()),
            _ => None,
        }).collect();
        assert_eq!(text_seen, "workingdone");
        let call_id = seen.iter().find_map(|update| match update {
            SessionUpdate::ToolCall {id, raw_input: Some(input), ..} if input == &json!({}) => Some(id),
            _ => None,
        }).unwrap();
        assert!(seen.iter().any(|update| matches!(update,
            SessionUpdate::ToolCallUpdate {id, status: Some(status), text: Some(text), ..}
                if id == call_id && status == "completed" && text == "tool result"
        )));
        started(&calls).await;
        let cancel = CancellationToken::new();
        let (out, ()) = tokio::join!(client.prompt(&id, text("stop work"), cancel.clone(), |_| {}), async {
            started(&calls).await;
            cancel.cancel();
        });
        assert_eq!(out.unwrap().stop_reason, "cancelled");
        client.close().await.unwrap();
        joined(task).await;

        let (client, task) = server(&rt, &dir);
        client.initialize().await.unwrap();
        let mut seen = Vec::new();
        client.load_session(&id, &dir.0, |update| seen.push(update)).await.unwrap();
        assert!(seen.contains(&SessionUpdate::UserMessageChunk("do work".into())));
        assert!(seen.contains(&SessionUpdate::AgentMessageChunk("done".into())));
        for _ in 0..7 {
            client.new_session(&dir.0).await.unwrap();
        }
        assert!(matches!(client.new_session(&dir.0).await, Err(ProtoError::Remote { code:-32010, message }) if message.contains("capacity")));
        client.close().await.unwrap();
        joined(task).await;
    }).await.unwrap();
}
