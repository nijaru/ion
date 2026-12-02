use super::*;
use rmcp::model::CallToolRequestParams;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::Command,
};

// Native root deliberately remains alive after stdin EOF. The PID check below
// detects both surviving processes and zombies, independently of SDK results.
const SERVER: &str = r#"
import json, os, sys, time
from pathlib import Path
Path('pid').write_text(str(os.getpid()))
mode = sys.argv[1]
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    method = request['method']
    if method == 'initialize':
        if mode == 'init-timeout':
            continue
        if mode == 'init-error':
            print(json.dumps({'jsonrpc': '2.0', 'id': request['id'],
                              'error': {'code': -32603, 'message': 'fixture init fault'}}), flush=True)
            continue
        result = {'protocolVersion': request['params']['protocolVersion'],
                  'capabilities': {'tools': {}}, 'serverInfo': {'name': 'owned', 'version': '1'}}
    elif method == 'tools/list':
        if mode == 'list-timeout':
            continue
        if mode == 'list-error':
            os.write(2, b'LIST_FAILURE_DIAGNOSTIC\n')
        result = {'tools': 'invalid' if mode == 'list-error' else
                  [{'name': 'log', 'inputSchema': {'type': 'object'}}] if mode == 'stderr-flood' else []}
    elif method == 'tools/call' and mode == 'stderr-flood':
        os.write(2, b'LOG_PREFIX\n\x1b[2J' + b'x' * (1024 * 1024))
        result = {'content': [{'type': 'text', 'text': 'logging completed'}]}
    else:
        continue
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
    if mode == 'blocked-send':
        time.sleep(60)
Path('eof').touch()
if mode == 'delayed-exit':
    time.sleep(0.3)
    Path('graceful').touch()
else:
    time.sleep(60)
"#;

#[tokio::test]
async fn native_roots_are_reaped_after_shutdown_and_failed_startup() {
    let root = std::env::temp_dir().join(format!("ion-mcp-lifecycle-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&root).unwrap();
    let cases = [
        "ready",
        "init-error",
        "init-timeout",
        "list-error",
        "list-timeout",
    ];
    // Separate roots allow timeout faults to run concurrently without sharing
    // protocol state or PID files.
    let checks = cases.map(|mode| {
        let root = root.join(mode);
        async move {
            fs::create_dir(&root).unwrap();
            let config = McpConfig::new(&root);
            config
                .add(
                    "owned",
                    McpServer::Stdio(McpStdioServer {
                        enabled: true,
                        description: None,
                        cwd: None,
                        env: Default::default(),
                        command: "python3".into(),
                        args: vec!["-c".into(), SERVER.into(), mode.into()],
                        exposure: McpExposure::Direct,
                        tool_exposure: Default::default(),
                    }),
                )
                .unwrap();
            let startup =
                McpTools::start(&config, &root, tokio_util::sync::CancellationToken::new())
                    .wait_for_all()
                    .await;
            let diagnostics = startup.diagnostics;
            assert!(
                startup.tools.is_some(),
                "admitted definition must survive startup failure"
            );
            let ready = startup
                .tools
                .as_ref()
                .is_some_and(|tools| !tools.servers().is_empty());
            let cleanup = match startup.tools {
                Some(tools) => tools.shutdown().await,
                None => Ok(()),
            };
            let pid = fs::read_to_string(root.join("pid")).unwrap();
            let process = Command::new("ps")
                .args(["-p", &pid, "-o", "pid="])
                .output()
                .await
                .unwrap();
            let gone = process.stdout.is_empty();
            // On regression, signal only a root still running our exact
            // fixture, not an unrelated process that reused this PID.
            if !gone {
                let command = Command::new("ps")
                    .args(["-ww", "-p", &pid, "-o", "command="])
                    .output()
                    .await
                    .unwrap();
                if String::from_utf8_lossy(&command.stdout)
                    .contains("Path('pid').write_text(str(os.getpid()))")
                {
                    Command::new("kill")
                        .args(["-KILL", &pid])
                        .status()
                        .await
                        .unwrap();
                }
            }
            assert!(process.stderr.is_empty(), "ps failed: {process:?}");
            assert!(gone, "{mode}: root PID {pid} survived or was not reaped");
            cleanup.unwrap();
            assert!(root.join("eof").exists(), "{mode}: stdin did not close");
            assert_eq!(ready, mode == "ready", "{mode}: {diagnostics:?}");
            if mode != "ready" {
                assert_eq!(diagnostics.len(), 1, "{mode}: {diagnostics:?}");
                let phase = if mode.starts_with("init") {
                    "initialization"
                } else {
                    "tool listing"
                };
                assert!(diagnostics[0].contains(phase), "{mode}: {diagnostics:?}");
                if mode == "list-error" {
                    // A listing failure after successful initialization must
                    // still expose the server's captured stderr reference.
                    assert!(diagnostics[0].contains("stderr"), "{mode}: {diagnostics:?}");
                    assert!(
                        diagnostics[0].contains("ion-mcp-stderr-"),
                        "{mode}: {diagnostics:?}"
                    );
                }
                let fault = if mode.ends_with("timeout") {
                    "timed out"
                } else {
                    "failed"
                };
                assert!(diagnostics[0].contains(fault), "{mode}: {diagnostics:?}");
            }
        }
    });
    join_all(checks).await;
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn shutdown_reaps_root_while_protocol_send_is_backpressured() {
    let root = std::env::temp_dir().join(format!("ion-mcp-blocked-send-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&root).unwrap();
    let connection = Connection::start(
        "blocked",
        McpServer::Stdio(McpStdioServer {
            enabled: true,
            description: None,
            cwd: None,
            env: Default::default(),
            command: "python3".into(),
            args: vec!["-c".into(), SERVER.into(), "blocked-send".into()],
            exposure: McpExposure::Direct,
            tool_exposure: Default::default(),
        }),
        &root,
        ChangeHandler(Arc::new(AtomicU64::new(0))),
        CancellationToken::new(),
        McpDiagnostics::RetainedFile,
    )
    .await
    .unwrap();
    let arguments = serde_json::from_value(json!({"payload":"x".repeat(1024 * 1024)})).unwrap();
    let call = connection
        .client
        .call_tool(CallToolRequestParams::new("blocked").with_arguments(arguments));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), call)
            .await
            .is_err()
    );
    let closed = tokio::time::timeout(Duration::from_secs(5), connection.shutdown()).await;
    // The fixture's kill_on_drop also signals the owned root on a failed check.
    // A successful controlled shutdown must already have reaped it.
    closed
        .expect("protocol send prevented owned shutdown")
        .unwrap();
    let pid = fs::read_to_string(root.join("pid")).unwrap();
    let process = Command::new("ps")
        .args(["-p", &pid, "-o", "pid="])
        .output()
        .await
        .unwrap();
    assert!(process.stderr.is_empty(), "ps failed: {process:?}");
    assert!(
        process.stdout.is_empty(),
        "backpressured root PID {pid} was not reaped"
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn stderr_is_bounded_private_and_drained_without_blocking_tool_results() {
    let root = std::env::temp_dir().join(format!("ion-mcp-stderr-{}", uuid::Uuid::now_v7()));
    check_stderr_flood(&root, None).await;
}

#[tokio::test]
async fn memory_stderr_drains_without_creating_a_capture_file() {
    // Isolate TMPDIR for Ion itself, not just for the MCP child. Don't mutate
    // the test runner's environment or scan a directory shared by other tests.
    const CHILD: &str = "ION_TEST_MCP_MEMORY_STDERR_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let captures = std::env::temp_dir();
        let workspace = captures.parent().unwrap().join("workspace");
        check_stderr_flood(&workspace, Some(&captures)).await;
        return;
    }
    let root = std::env::temp_dir().join(format!("ion-mcp-memory-{}", uuid::Uuid::now_v7()));
    let captures = root.join("captures");
    fs::create_dir_all(&captures).unwrap();
    let (_, module) = module_path!().split_once("::").unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::memory_stderr_drains_without_creating_a_capture_file"),
        ])
        .env(CHILD, "1")
        .env("TMPDIR", &captures)
        .output()
        .await;
    fs::remove_dir_all(root).unwrap();
    let child = child.unwrap();
    assert!(child.status.success(), "{child:?}");
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
}

async fn check_stderr_flood(root: &std::path::Path, memory_captures: Option<&std::path::Path>) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir(root).unwrap();
    let config = McpConfig::new(root);
    config
        .add(
            "owned",
            McpServer::Stdio(McpStdioServer {
                enabled: true,
                description: None,
                cwd: None,
                env: Default::default(),
                command: "python3".into(),
                args: vec!["-c".into(), SERVER.into(), "stderr-flood".into()],
                exposure: McpExposure::Direct,
                tool_exposure: Default::default(),
            }),
        )
        .unwrap();
    let stop = CancellationToken::new();
    let startup = if memory_captures.is_some() {
        let memory = McpTools::prepare(&config, root, stop.clone(), McpDiagnostics::Memory);
        let retained = McpTools::prepare(&config, root, stop, McpDiagnostics::RetainedFile);
        assert!(
            !memory
                .tools
                .as_ref()
                .unwrap()
                .same_scope(&retained.tools.unwrap())
        );
        memory
    } else {
        McpTools::start(&config, root, stop)
    };
    let source = startup.wait_for_all().await.tools.unwrap();
    let tools = ion_core::ToolSet::new([source.clone() as Arc<dyn ToolSource>]);
    let call = ion_ai::ToolCall {
        id: "logs".into(),
        name: "mcp__5_owned__log".into(),
        arguments: json!({}),
        raw_arguments: None,
    };
    let output = tools
        .snapshot()
        .execute(ion_core::ToolInvocation::untracked(
            &call,
            CancellationToken::new(),
        ))
        .await;
    let has_live_capture =
        memory_captures.is_some_and(|dir| fs::read_dir(dir).unwrap().next().is_some());
    source.shutdown().await.unwrap();
    let log = source.servers()[0]
        .stderr
        .as_ref()
        .unwrap()
        .snapshot()
        .unwrap();
    let live = &output.value["server_stderr"]["owned"];
    if let Some(dir) = memory_captures {
        assert!(!has_live_capture, "memory mode created a live file");
        assert!(fs::read_dir(dir).unwrap().next().is_none());
        assert_eq!(live["retention"], "memory", "{output:?}");
        assert_eq!(log["retention"], "memory");
        assert!(live.get("path").is_none());
        assert!(log.get("path").is_none());
        let pid = fs::read_to_string(root.join("pid")).unwrap();
        let process = Command::new("ps")
            .args(["-p", &pid, "-o", "pid="])
            .output()
            .await
            .unwrap();
        assert!(process.stderr.is_empty(), "ps failed: {process:?}");
        assert!(
            process.stdout.is_empty(),
            "memory-mode root {pid} was not reaped"
        );
    } else {
        let path = std::path::Path::new(log["path"].as_str().unwrap());
        let captured = fs::read(path).unwrap();
        let mode = fs::metadata(path).unwrap().permissions().mode();
        fs::remove_file(path).unwrap();
        assert!(live["path"].is_string(), "{output:?}");
        assert_eq!(captured.len(), 64 * 1024);
        assert!(captured.starts_with(b"LOG_PREFIX\n\x1b[2J"));
        assert_eq!(mode & 0o777, 0o600);
    }
    fs::remove_dir_all(root).unwrap();
    assert!(!output.is_error, "{output:?}");
    assert_eq!(output.value["content"], "logging completed");
    assert_eq!(
        log["total_bytes"],
        1024 * 1024 + b"LOG_PREFIX\n\x1b[2J".len()
    );
    assert_eq!(log["retained_bytes"], 64 * 1024);
    assert_eq!(
        log["omitted_bytes"],
        1024 * 1024 + b"LOG_PREFIX\n\x1b[2J".len() - 64 * 1024
    );
    assert_eq!(log["eof"], true);
    assert!(log["capture_error"].is_null());
}

#[tokio::test]
async fn cancelled_shutdown_waiter_does_not_abandon_graceful_close() {
    let root = std::env::temp_dir().join(format!("ion-mcp-close-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&root).unwrap();
    let config = McpConfig::new(&root);
    config
        .add(
            "owned",
            McpServer::Stdio(McpStdioServer {
                enabled: true,
                description: None,
                cwd: None,
                env: Default::default(),
                command: "python3".into(),
                args: vec!["-c".into(), SERVER.into(), "delayed-exit".into()],
                exposure: McpExposure::Direct,
                tool_exposure: Default::default(),
            }),
        )
        .unwrap();
    let source = McpTools::start(&config, &root, tokio_util::sync::CancellationToken::new())
        .wait_for_all()
        .await
        .tools
        .unwrap();
    let mut closing = Box::pin(source.shutdown());
    let released = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                result = &mut closing => panic!("shutdown settled before delayed root exit: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
            if root.join("eof").exists() { break; }
        }
    }).await;
    drop(closing);
    // Cleanup continues without a waiter; cancellation must not kill the root early.
    let graceful = tokio::time::timeout(Duration::from_secs(2), async {
        while !root.join("graceful").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    let joined = source.shutdown().await;
    let pid = fs::read_to_string(root.join("pid")).unwrap();
    let process = Command::new("ps")
        .args(["-p", &pid, "-o", "pid="])
        .output()
        .await
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    released.unwrap();
    joined.unwrap();
    assert!(
        graceful,
        "cancelled waiter interrupted the root's graceful close"
    );
    assert!(process.stderr.is_empty());
    assert!(process.stdout.is_empty(), "root PID {pid} was not reaped");
}

#[tokio::test]
async fn failed_http_startup_closes_pending_request_before_runtime_teardown() {
    let root = std::env::temp_dir().join(format!("ion-mcp-http-startup-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&root).unwrap();
    let checks = [false, true].map(|sse| {
        let root = root.join(if sse { "sse" } else { "headers" });
        async move {
            fs::create_dir(&root).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            // Keep the runtime and mock server alive after connect returns.
            // CLI exit alone could hide a worker detached during initialization.
            let mut server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = [0; 4096];
                let received = socket.read(&mut bytes).await.unwrap();
                assert!(bytes[..received].starts_with(b"POST "));
                if sse {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
                }
                // Never complete the HTTP response. Successful startup cleanup
                // must close this socket while our server task is still alive.
                socket.read_to_end(&mut Vec::new()).await.unwrap();
            });
            let config = McpConfig::new(&root);
            config.add("stalled", McpServer::Http(McpHttpServer {
                enabled: true,
                description: None,
                url: format!("http://{address}/mcp"), bearer_token_env: None,
                protocol_version: None,
                headers: Default::default(),
                exposure: McpExposure::Direct,
                tool_exposure: Default::default(),
            })).unwrap();
            let startup = McpTools::start(&config, &root, tokio_util::sync::CancellationToken::new()).wait_for_all().await;
            let closed = tokio::time::timeout(Duration::from_secs(1), &mut server).await;
            if closed.is_err() {
                server.abort();
                let _ = server.await;
            }
            assert!(closed.is_ok(), "HTTP startup detached a pending request (SSE: {sse})");
            closed.unwrap().unwrap();
            let tools = startup.tools.expect("retain the admitted unavailable server");
            assert!(tools.clone().registrations().is_empty());
            tools.shutdown().await.unwrap();
            assert_eq!(startup.diagnostics.len(), 1);
            assert!(startup.diagnostics[0].contains("initialization timed out"), "{:?}", startup.diagnostics);
        }
    });
    join_all(checks).await;
    fs::remove_dir_all(root).unwrap();
}
