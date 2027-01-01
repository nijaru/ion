use ion_proto::acp::client::ClientConfig;
use rustix::{
    io::Errno,
    process::{Pid, test_kill_process, test_kill_process_group},
};

use super::*;

fn shell(script: &str) -> ClientConfig {
    let mut cfg = ClientConfig::new("/bin/sh");
    cfg.args = vec!["-c".into(), script.into()];
    cfg.request_timeout = DEADLINE;
    cfg
}

#[tokio::test]
async fn interrupted_prompt_keeps_only_sanitized_peer_diagnostics() {
    let mut cfg = shell(
        r#"
        IFS= read -r req || exit 90
        printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}'
        IFS= read -r req || exit 91
        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s"}}'
        IFS= read -r req || exit 92
        printf 'fixture failed %s\033[31m\n' "$ION_TEST_SECRET" >&2
        exit 23
    "#,
    );
    cfg.env
        .push(("ION_TEST_SECRET".into(), "private-credential-123".into()));
    let backend = ion_agent::ExecutionBackend::Agent(Arc::new(acp::AcpBackend::new("mock", cfg)));
    let mut route = model();
    route.model = ModelId("default".into());
    let session = ion_agent::RuntimeBuilder::new(backend, route)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let end = timeout(DEADLINE, session.prompt("go"))
        .await
        .unwrap()
        .unwrap();
    let ion_session::TurnOutcome::Failed(msg) = end.outcome else {
        panic!()
    };
    assert!(
        msg.contains("unknown") && msg.contains("exit status: 23"),
        "{msg}"
    );
    assert!(msg.contains("fixture failed [redacted]"));
    assert!(!msg.contains("private-credential") && !msg.contains('\x1b'));
    session.close().await.unwrap();
}

#[tokio::test]
async fn inherited_stderr_preserves_the_exited_peers_diagnostic() {
    let mut cfg = shell(
        r#"
        IFS= read -r req || exit 90
        exec python3 -I - <<'PY'
import os, select
r, w = os.pipe()
if os.fork() == 0:
    os.setsid()
    os.close(r)
    os.close(1)
    os.write(w, b'1')
    os.close(w)
    # Hold stderr past the drain deadline, then exit when Ion closes its end.
    poll = select.poll()
    poll.register(2, select.POLLERR | select.POLLHUP)
    poll.poll(5000)
    os._exit(0)
os.close(w)
if os.read(r, 1) != b'1':
    os._exit(91)
os.write(2, b'peer failed: fixture-value\nlast line\n')
os._exit(23)
PY
    "#,
    );
    cfg.env
        .push(("ION_TEST_VALUE".into(), "fixture-value".into()));
    let client = AcpClient::spawn(cfg).await.unwrap();
    let msg = timeout(Duration::from_secs(3), client.initialize())
        .await
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(msg.contains("exit status: 23"), "{msg}");
    assert!(msg.contains("peer failed: [redacted]\nlast line"), "{msg}");
    assert!(!msg.contains("fixture-value"));
    client.close().await.unwrap();
}

#[tokio::test]
async fn child_exit_fails_pending_requests_with_bounded_redacted_stderr() {
    let mut cfg = shell(
        r#"
        IFS= read -r req && IFS= read -r req || exit 90
        printf 'early diagnostic should be evicted\n' >&2
        i=0
        while [ "$i" -lt 4096 ]; do
            printf 'padding padding padding padding padding padding\n' >&2
            i=$((i+1))
        done
        printf 'final diagnostic %s\033[31m\n' "$ION_TEST_SECRET" >&2
        exit 23
    "#,
    );
    cfg.env
        .push(("ION_TEST_SECRET".into(), "private-credential-123".into()));
    let client = AcpClient::spawn(cfg).await.unwrap();
    let (a, b) = timeout(DEADLINE, async {
        tokio::join!(client.initialize(), client.authenticate("login"))
    })
    .await
    .unwrap();
    for msg in [a.unwrap_err().to_string(), b.unwrap_err().to_string()] {
        assert!(msg.contains("exit status: 23"), "{msg}");
        assert!(msg.contains("final diagnostic [redacted]"));
        assert!(!msg.contains("private-credential") && !msg.contains("early diagnostic"));
        assert!(!msg.contains('\x1b') && msg.len() < 17 * 1024);
    }
    client.close().await.unwrap();
}

#[tokio::test]
async fn spawned_peer_receives_mcp_servers_but_diagnostics_hide_values() {
    let mut cfg = shell(
        r#"
        IFS= read -r req || exit 90
        printf '%s\n' "$req" >&2
        exit 1
    "#,
    );
    cfg.mcp_servers = vec![
        json!({"name":"bridge", "command":"mcp", "args":[], "env":[{"name":"KEY", "value":"private-env"}]}),
        json!({"name":"web", "type":"http", "url":"https://example.org", "headers":[{"name":"Authorization", "value":"private-header"}]}),
    ];
    let client = AcpClient::spawn(cfg).await.unwrap();
    let msg = client
        .new_session(std::path::Path::new("/"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        msg.contains("bridge") && msg.contains("Authorization"),
        "{msg}"
    );
    assert!(!msg.contains("private-"), "{msg}");
    client.close().await.unwrap();
}

#[tokio::test]
async fn bridge_redacts_the_header_and_bare_credential_on_setup_failure() {
    let cfg = shell(
        r#"
        IFS= read -r req || exit 90
        printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":true}}}}'
        IFS= read -r req || exit 91
        token=${req#*Bearer }
        token=${token%%\"*}
        [ ${#token} -eq 64 ] || exit 92
        printf 'header=Bearer %s bare=%s\n' "$token" "$token" >&2
        exit 23
    "#,
    );
    let backend = ion_agent::ExecutionBackend::Agent(Arc::new(
        acp::AcpBackend::new("mock", cfg).with_tool_bridge(),
    ));
    let session = ion_agent::RuntimeBuilder::new(backend, model())
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let end = timeout(DEADLINE, session.prompt("go"))
        .await
        .unwrap()
        .unwrap();
    let ion_session::TurnOutcome::Failed(msg) = end.outcome else {
        panic!()
    };
    assert!(msg.contains("header=[redacted] bare=[redacted]"), "{msg}");
    session.close().await.unwrap();
}

#[tokio::test]
async fn close_reaps_uncooperative_child() {
    let client = AcpClient::spawn(shell(
        r#"
        trap '' TERM
        IFS= read -r req || exit 90
        printf '{"jsonrpc":"2.0","id":0,"result":{"sessionId":"%s"}}\n' "$$"
        while :; do :; done
    "#,
    ))
    .await
    .unwrap();
    let pid = client
        .new_session(std::path::Path::new("/"))
        .await
        .unwrap()
        .id
        .parse()
        .unwrap();
    timeout(DEADLINE, client.close()).await.unwrap().unwrap();
    assert_eq!(
        test_kill_process(Pid::from_raw(pid).unwrap()),
        Err(Errno::SRCH)
    );
}

#[tokio::test]
async fn backend_confirms_grouped_antigravity_effort_and_joins_process_group() {
    use ion_agent::{Effort, ExecutionBackend, RuntimeBuilder};
    let cfg = shell(
        r#"
        IFS= read -r req || exit 90
        printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}'
        IFS= read -r req || exit 91
        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","configOptions":[{"id":"model","type":"select","currentValue":"neon-low","options":[{"value":"neon-low"},{"value":"neon-high"}]}]}}'
        IFS= read -r req || exit 92
        case "$req" in *session/set_config_option*neon-high*) ;; *) exit 93;; esac
        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"configOptions":[{"id":"model","type":"select","currentValue":"neon-high"}]}}'
        IFS= read -r req || exit 94
        sleep 60 &
        worker=$!
        trap 'wait "$worker"; exit 0' TERM
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$$"
        printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
        IFS= read -r req || exit 95
        case "$req" in *session/prompt*) ;; *) exit 96;; esac
        printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
        wait "$worker"
    "#,
    );
    let backend = ExecutionBackend::Agent(Arc::new(acp::AcpBackend::new("mock", cfg)));
    let model = ModelRef {
        provider: ProviderId("antigravity".into()),
        model: ModelId("neon".into()),
    };
    let session = RuntimeBuilder::new(backend, model)
        .effort(Effort::High)
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let result = timeout(DEADLINE, session.prompt("go"))
        .await
        .unwrap()
        .unwrap();
    let pid = Pid::from_raw(result.text.parse().unwrap()).unwrap();
    let next = timeout(DEADLINE, session.prompt("continue"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.outcome, ion_session::TurnOutcome::Completed);
    assert!(
        timeout(DEADLINE, session.close())
            .await
            .unwrap()
            .unwrap()
            .cleanup_errors
            .is_empty()
    );
    assert_eq!(test_kill_process_group(pid), Err(Errno::SRCH));
}

#[tokio::test]
async fn close_terminates_child_process_group() {
    let client = AcpClient::spawn(shell(
        r#"
        IFS= read -r req || exit 90
        sleep 60 &
        worker=$!
        trap 'wait "$worker"; exit 0' TERM
        printf '{"jsonrpc":"2.0","id":0,"result":{"sessionId":"%s:%s"}}\n' "$$" "$worker"
        wait "$worker"
    "#,
    ))
    .await
    .unwrap();
    let id = client
        .new_session(std::path::Path::new("/"))
        .await
        .unwrap()
        .id;
    let (leader, worker) = id.split_once(':').unwrap();
    let pid = |s: &str| Pid::from_raw(s.parse().unwrap()).unwrap();
    timeout(DEADLINE, client.close()).await.unwrap().unwrap();
    assert_eq!(test_kill_process_group(pid(leader)), Err(Errno::SRCH));
    assert_eq!(test_kill_process(pid(worker)), Err(Errno::SRCH));
}

#[tokio::test]
async fn multiline_secret_wrapped_across_stderr_eviction_is_redacted() {
    let secret = "SECRET-LINE-ONE\nSECRET-LINE-TWO-TRAILING";
    let mut cfg = shell(
        r#"
        IFS= read -r req || exit 90
        i=0
        while [ "$i" -lt 320 ]; do
            printf 'padding-before-secret-padding-before-secret-0123456789\n' >&2
            i=$((i+1))
        done
        printf 'prefix %s suffix\n' "$ION_MULTI_SECRET" >&2
        i=0
        while [ "$i" -lt 295 ]; do
            printf 'padding-after-secret-padding-after-secret-0123456789ab\n' >&2
            i=$((i+1))
        done
        exit 19
    "#,
    );
    cfg.env.push(("ION_MULTI_SECRET".into(), secret.into()));
    let client = AcpClient::spawn(cfg).await.unwrap();
    let msg = timeout(DEADLINE, client.initialize())
        .await
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(msg.contains("exit status: 19"), "{msg}");
    assert!(!msg.contains("SECRET-LINE-ONE"), "{msg}");
    assert!(!msg.contains("SECRET-LINE-TWO-TRAILING"), "{msg}");
    client.close().await.unwrap();
}
