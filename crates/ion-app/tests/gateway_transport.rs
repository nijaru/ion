//! Public SDK test: no CLI or TUI required.
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use ion_ai::{BoxFuture, ModelRef};
use ion_app::{
    Application, CodingApplication, Delivery, GatewayRequest, GatewayResponse, GatewaySendError,
    GatewayTransport, Host, OperationOutcome, SavedSelection, SessionControl, SessionOptions,
    SessionTarget, TurnResult, UserInput, Wire,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::Notify,
};
use tokio_util::sync::CancellationToken;

const KEY: &str = "sdk-gateway-credential";
const LIMIT: Duration = Duration::from_secs(10);

struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Dispatch {
    client: reqwest::Client,
    endpoint: String,
    calls: AtomicUsize,
    mode: AtomicU8,
    waiting: Notify,
    dropped: AtomicBool,
}

struct Active<'a>(&'a AtomicBool);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl GatewayTransport for Dispatch {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewaySendError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.method(), reqwest::Method::POST);
            assert_eq!(request.url().as_str(), self.endpoint);
            let auth = &request.headers()["authorization"];
            assert!(auth.is_sensitive() && auth.to_str().unwrap() == format!("Bearer {KEY}"));
            let body: Value =
                serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
            assert_eq!(body["model"], "exact");
            assert_eq!(body["max_tokens"], 1200);
            assert!(body.get("max_completion_tokens").is_none());
            match self.mode.load(Ordering::SeqCst) {
                0 => self
                    .client
                    .execute(request)
                    .await
                    .map_err(|_| GatewaySendError),
                1 => Err(GatewaySendError),
                _ => {
                    let _active = Active(&self.dropped);
                    self.waiting.notify_one();
                    std::future::pending().await
                }
            }
        })
    }
}

fn selection(endpoint: String) -> SavedSelection {
    SavedSelection {
        provider: "external-sdk".into(),
        model: "exact".into(),
        endpoint: Some(endpoint),
        wire: Some(Wire::ChatCompletions),
        api_key_env: None,
        gateway: ion_app::GatewayOptions {
            chat_token_field: Some(ion_app::ChatTokenField::MaxTokens),
            ..Default::default()
        },
        context_window_tokens: None,
        max_output_tokens: Some(1200),
        image_input: false,
    }
}

fn tool_delta(name: &str, arguments: Value) -> Value {
    json!({"tool_calls":[{"index":0,"id":format!("call-{name}"),"type":"function",
        "function":{"name":name,"arguments":arguments.to_string()}}]})
}

async fn serve(listener: &TcpListener, cwd: &Path) -> Result<()> {
    for step in 0..3 {
        let (socket, _) = listener.accept().await?;
        let mut socket = BufReader::new(socket);
        let mut length = None;
        let mut line = String::new();
        socket.read_line(&mut line).await?;
        ensure!(line == "POST /v1/chat/completions HTTP/1.1\r\n");
        loop {
            line.clear();
            ensure!(socket.read_line(&mut line).await? > 0, "headers truncated");
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse::<usize>()?);
            }
        }
        let mut body = vec![0; length.context("missing body length")?];
        socket.read_exact(&mut body).await?;
        let body: Value = serde_json::from_slice(&body)?;
        let (delta, finish) = match step {
            0 => (
                tool_delta(
                    "subagent",
                    json!({"action":"start", "task":"Must not inherit the gateway"}),
                ),
                "tool_calls",
            ),
            1 => {
                let tail = body["messages"].as_array().unwrap().last().unwrap();
                ensure!(
                    tail["role"] == "tool"
                        && tail["content"]
                            .to_string()
                            .contains("custom gateway transport is not available to subagents"),
                    "child was not refused: {tail}"
                );
                (
                    tool_delta(
                        "write",
                        json!({"path":"report.txt", "content":"observed SDK effect\n"}),
                    ),
                    "tool_calls",
                )
            }
            _ => {
                ensure!(std::fs::read(cwd.join("report.txt"))? == b"observed SDK effect\n");
                (json!({"content":"SDK_COMPLETE"}), "stop")
            }
        };
        let first = json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]});
        let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]});
        let payload = format!("data: {first}\n\ndata: {end}\n\ndata: [DONE]\n\n");
        let headers = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        );
        socket.write_all(headers.as_bytes()).await?;
        socket.write_all(payload.as_bytes()).await?;
        socket.shutdown().await?;
    }
    Ok(())
}

fn submit(control: &mut SessionControl<()>, text: &str) -> Result<ion_app::InputId> {
    control
        .submit(
            Delivery::Start,
            UserInput::Prompt {
                text: text.into(),
                attachments: vec![],
            },
            (),
        )
        .map_err(|failure| failure.reason)
}

fn answer(result: TurnResult<()>) -> Result<String> {
    if let TurnResult::Settled(settled) = result
        && let OperationOutcome::Turn(result) = settled.outcome
    {
        return result.map_err(Into::into);
    }
    anyhow::bail!("expected exact Turn settlement")
}

#[tokio::test]
async fn custom_dispatch_is_scoped_once_and_never_falls_back() -> Result<()> {
    let root = Root(std::env::temp_dir().join(format!("ion-gateway-{}", uuid::Uuid::now_v7())));
    let cwd = root.0.join("workspace");
    let other = root.0.join("other");
    std::fs::create_dir_all(&cwd)?;
    std::fs::create_dir_all(&other)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1/chat/completions", listener.local_addr()?);
    let host = Arc::new(Host::new(root.0.join("config"), root.0.join("state")));
    host.credentials().save_api_key("external-sdk", KEY)?;
    let saved = selection(endpoint.clone());
    let selected = host.models().save_default(&saved)?;
    let dispatch = Arc::new(Dispatch {
        client: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?,
        endpoint,
        calls: AtomicUsize::new(0),
        mode: AtomicU8::new(0),
        waiting: Notify::new(),
        dropped: AtomicBool::new(false),
    });
    let catalog = host.models().resolve_identity(&ModelRef {
        provider: "openai".into(),
        model: "gpt-6.2-sol".into(),
    })?;
    assert!(
        CodingApplication::new(host.clone(), None)
            .with_gateway_transport(&cwd, &catalog, dispatch.clone())
            .is_err()
    );
    let app = CodingApplication::new(host.clone(), None)
        .with_tool_selection(ion_core::ToolSelection::include([
            "subagent".into(),
            "write".into(),
        ]))
        .with_gateway_transport(&cwd, &selected, dispatch.clone())?;
    assert!(
        app.runtime(Some(&other), Some(&selected.identity()), None)
            .is_err()
    );
    assert!(
        app.workspace_recipe(&other, CancellationToken::new())
            .is_err()
    );
    let mut changed = saved.clone();
    changed.endpoint = Some("http://127.0.0.1:1/changed/chat/completions".into());
    host.models().save_default(&changed)?;
    assert!(
        app.runtime(Some(&cwd), Some(&selected.identity()), None)
            .is_err()
    );
    host.models().save_default(&saved)?;
    assert_eq!(dispatch.calls.load(Ordering::SeqCst), 0);

    let resources = host.resources(&cwd)?;
    let mut control = app
        .open_session(
            SessionTarget::Create(root.0.join("session.sqlite")),
            cwd.clone(),
            selected,
            SessionOptions::default(),
            resources,
            CancellationToken::new(),
        )
        .join()
        .await?
        .into_application_control::<()>();
    let id = submit(&mut control, "Write a report")?;
    let (_, result) = tokio::time::timeout(LIMIT, async {
        tokio::try_join!(serve(&listener, &cwd), control.wait_turn(id))
    })
    .await??;
    assert_eq!(answer(result)?, "SDK_COMPLETE");
    assert_eq!(dispatch.calls.load(Ordering::SeqCst), 3);

    dispatch.mode.store(1, Ordering::SeqCst);
    let id = submit(&mut control, "Transport failure")?;
    let error = answer(tokio::time::timeout(LIMIT, control.wait_turn(id)).await??).unwrap_err();
    assert!(
        error.to_string().contains("dispatch outcome is unknown"),
        "{error:#}"
    );
    assert_eq!(dispatch.calls.load(Ordering::SeqCst), 4);

    dispatch.mode.store(2, Ordering::SeqCst);
    let id = submit(&mut control, "Cancel the waiting send")?;
    tokio::time::timeout(LIMIT, async {
        tokio::select! {
            _ = dispatch.waiting.notified() => Ok(()),
            _ = control.wait_turn(id) => Err(anyhow::anyhow!("settled before cancellation fixture started")),
        }
    }).await??;
    control.request_stop();
    assert!(answer(tokio::time::timeout(LIMIT, control.wait_turn(id)).await??).is_err());
    assert!(dispatch.dropped.load(Ordering::SeqCst));
    assert_eq!(dispatch.calls.load(Ordering::SeqCst), 5);
    let report = tokio::time::timeout(LIMIT, control.begin_close().join()).await??;
    assert!(report.cleanup_errors.is_empty());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err(),
        "native fallback connected to the gateway"
    );
    Ok(())
}
