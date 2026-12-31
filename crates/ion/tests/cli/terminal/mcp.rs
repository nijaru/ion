use super::*;

pub(super) const ECHO: &str = "mcp__demo__echo";
pub(super) const SCHEMA: &str = r#"{"type":"object"}"#;

pub(super) fn configure(cli: &Cli, home: &IonHome) {
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    let server = r#"
import json, os, sys, time
with open('starts', 'a') as f: f.write('x')
with open('server.pid', 'w') as f: f.write(str(os.getpid()) + '\n')
def gate(name):
    if os.path.exists('hold-' + name):
        with open(name + '.pid', 'w') as f: f.write(str(os.getpid()) + '\n')
        while os.path.exists('hold-' + name): time.sleep(.01)
for line in sys.stdin:
    msg = json.loads(line)
    method = msg['method']
    if method == 'initialize':
        with open('schema') as f: schema = json.load(f)
        result = {'protocolVersion':'2025-03-26','capabilities':{'tools':{}},'serverInfo':{'name':'demo','version':'1'}}
    elif method == 'notifications/initialized': continue
    elif method == 'tools/list':
        gate('list')
        result = {'tools':[{'name':'echo','description':'fixture','inputSchema':schema}]}
    elif method == 'tools/call':
        gate('call')
        result = {'content':[{'type':'text','text':'MCP call completed'}]}
    else: raise AssertionError(method)
    print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':result}), flush=True)
with open('shutdown', 'w') as f: f.write(str(os.getpid()))
"#;
    fs::write(
        home.path().join("mcp.json"),
        json!({"servers":{"demo":{"command":python,"args":["-u","-c",server],"cwd":cli.path()}}})
            .to_string(),
    )
    .unwrap();
    fs::write(cli.path().join("schema"), SCHEMA).unwrap();
}

#[tokio::test]
async fn launch_allowlist_blocks_mcp_discovery_even_after_reload() {
    use super::sessions::{request, say};
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("a", sock.local_addr().unwrap())]);
    configure(&cli, &home);
    let mut tty = Pty::open(&mut cli.cmd(["--tools", "read"]));
    tty.ready().await;
    for prompt in ["first", "second"] {
        if prompt == "second" {
            tty.send("/reload\r").await;
            tty.until_visible("Reloaded configuration").await;
        }
        tty.send(&format!("{prompt}\r")).await;
        let offered = extensions::call(&sock, "mcp_search", json!({})).await;
        let (mut conn, req) = request(&sock).await;
        assert!(!cli.path().join("starts").exists());
        assert_eq!(offered["tools"].as_array().unwrap().len(), 1);
        assert_eq!(offered["tools"][0]["function"]["name"], "read");
        let result = req["messages"].as_array().unwrap().last().unwrap();
        assert!(result["content"].as_str().unwrap().contains("unknown tool"));
        say(&mut conn, &format!("{prompt} complete")).await;
        tty.until_idle(&format!("{prompt} complete")).await;
    }
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn reload_reaps_started_mcp_server_and_replaces_catalog() {
    use super::sessions::{request, say};
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("a", sock.local_addr().unwrap())]);
    configure(&cli, &home);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "reload.db"]));
    tty.ready().await;
    tty.send("activate fixture\r").await;
    activate(&sock).await;
    let (mut conn, req) = request(&sock).await;
    assert!(req["tools"].to_string().contains("mcp_search"));
    let pid = entered(&cli, "server").await;
    rustix::process::test_kill_process(pid).unwrap();
    say(&mut conn, "fixture ready").await;
    // The journal can settle before the terminal accepts /reload.
    tty.until_idle("fixture ready").await;
    let history = ion_session::SqliteHistory::open(cli.path().join("reload.db")).unwrap();
    settled(&history).await;
    fs::remove_file(home.path().join("mcp.json")).unwrap();
    tty.send("/reload\r").await;
    tty.until_visible("Reloaded configuration and resources")
        .await;
    assert_eq!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    );
    assert_eq!(
        fs::read_to_string(cli.path().join("shutdown")).expect("server must finish EOF cleanup"),
        pid.to_string()
    );
    tty.send("check catalog\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["model"], "a");
    assert!(!req["tools"].to_string().contains("mcp_"));
    say(&mut conn, "catalog checked").await;
    tty.until_idle("catalog checked").await;
    settled(&history).await;
    tty.send("/quit\r").await;
    tty.done().await;
}

pub(super) async fn activate(sock: &TcpListener) {
    extensions::call(sock, "mcp_search", json!({})).await;
}

pub(super) async fn entered(cli: &Cli, name: &str) -> rustix::process::Pid {
    let path = cli.path().join(format!("{name}.pid"));
    timeout(WAIT, async {
        let mut poll = tokio::time::interval(Duration::from_millis(5));
        loop {
            if let Ok(s) = fs::read_to_string(&path)
                && let Some(pid) = s.strip_suffix('\n').and_then(|s| s.parse().ok())
            {
                return rustix::process::Pid::from_raw(pid).unwrap();
            }
            poll.tick().await;
        }
    })
    .await
    .unwrap()
}
