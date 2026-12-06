use ion_proto::acp::client::ClientConfig;
use nix::{
    errno::Errno,
    sys::signal::{kill, killpg},
    unistd::Pid,
};

use super::*;

fn shell(script: &str) -> ClientConfig {
    let mut cfg = ClientConfig::new("/bin/sh");
    cfg.args = vec!["-c".into(), script.into()];
    cfg.request_timeout = DEADLINE;
    cfg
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
    let client = AcpClient::spawn(cfg).unwrap();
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
async fn close_reaps_uncooperative_child() {
    let client = AcpClient::spawn(shell(
        r#"
        trap '' TERM
        IFS= read -r req || exit 90
        printf '{"jsonrpc":"2.0","id":0,"result":{"sessionId":"%s"}}\n' "$$"
        while :; do :; done
    "#,
    ))
    .unwrap();
    let pid = client
        .new_session(std::path::Path::new("/"))
        .await
        .unwrap()
        .parse()
        .unwrap();
    timeout(DEADLINE, client.close()).await.unwrap().unwrap();
    assert_eq!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH));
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
    .unwrap();
    let id = client.new_session(std::path::Path::new("/")).await.unwrap();
    let (leader, worker) = id.split_once(':').unwrap();
    let pid = |s: &str| Pid::from_raw(s.parse().unwrap());
    timeout(DEADLINE, client.close()).await.unwrap().unwrap();
    assert_eq!(killpg(pid(leader), None), Err(Errno::ESRCH));
    assert_eq!(kill(pid(worker), None), Err(Errno::ESRCH));
}
