#![cfg(test)]
#![allow(clippy::unwrap_used)]

#[cfg(unix)]
#[path = "../../../tests/support/pty.rs"]
mod pty;

#[cfg(unix)]
#[path = "../../../tests/support/shipping.rs"]
mod shipping;

#[cfg(unix)]
#[path = "cli/acp_connect.rs"]
mod acp_connect;
#[path = "cli/auth.rs"]
mod auth;
#[path = "cli/loopback.rs"]
mod loopback;
#[path = "cli/offline.rs"]
mod offline;
#[path = "cli/startup.rs"]
mod startup;
#[path = "cli/worktree.rs"]
mod worktree;

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(15);

struct Cli {
    dir: TempDir,
}

impl Cli {
    fn new() -> Self {
        Self {
            dir: tempdir().unwrap(),
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn home(&self) -> PathBuf {
        self.path().join("ion-home")
    }

    fn user_home(&self) -> PathBuf {
        self.path().join("user-home")
    }

    fn cmd(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ion"));
        // Opening a model picker must never discover a developer's real agy.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let isolated = std::env::split_paths(&path).filter(|p| {
            !p.join(format!("agy{}", std::env::consts::EXE_SUFFIX))
                .is_file()
        });
        cmd.args(args)
            .env("PATH", std::env::join_paths(isolated).unwrap())
            .current_dir(self.path())
            .env("ION_HOME", self.home())
            .env("HOME", self.user_home())
            .env("USERPROFILE", self.user_home())
            .env_remove("OSC7577_TOKEN")
            .env_remove("OPENAI_API_KEY")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env_remove("DEEPSEEK_API_KEY")
            .env_remove("PARALLEL_API_KEY")
            .env_remove("EXA_API_KEY")
            .env_remove("BRAVE_API_KEY")
            .env_remove("X_API_BEARER_TOKEN")
            .env_remove("OPENROUTER_API_KEY")
            .env_remove("XIAOMI_API_KEY")
            .env_remove("META_API_KEY")
            .env_remove("ION_OAUTH_ISSUER")
            .env_remove("ION_CODEX_ENDPOINT")
            .env_remove("ION_OAUTH_CALLBACK_PORT")
            .kill_on_drop(true);
        cmd
    }

    async fn run(&self, args: &[&str]) -> Output {
        run(&mut self.cmd(args)).await
    }

    async fn use_local(&self, url: &str) {
        success(
            self.run(&["use", "local", "test", "--wire", "chat", "--endpoint", url])
                .await,
        );
    }
}

async fn run(cmd: &mut Command) -> Output {
    timeout(WAIT, cmd.stdin(Stdio::null()).output())
        .await
        .unwrap()
        .unwrap()
}

fn success(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn decode(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}

#[tokio::test]
async fn version_models_and_use() {
    let cli = Cli::new();
    assert_eq!(
        success(cli.run(&["--version"]).await).trim(),
        concat!("ion ", env!("CARGO_PKG_VERSION"))
    );
    let models = success(cli.run(&["models"]).await);
    for id in [
        "openai",
        "openai-codex",
        "anthropic",
        "google",
        "deepseek",
        "openrouter",
        "xiaomi",
        "meta",
    ] {
        assert!(models.contains(id));
    }
    cli.use_local("http://127.0.0.1:8080/v1").await;
    let report = decode(&success(cli.run(&["config", "--json"]).await));
    assert_eq!(report["active"], "local/test");
    assert_eq!(report["subagents"], false);
    assert_eq!(report["agent_compaction"], true);
    assert_eq!(report["compaction"]["enabled"], true);
    let models = decode(&success(cli.run(&["--json", "models"]).await));
    assert_eq!(models["routes"][0]["model"], "test");

    success(cli.run(&["use", "openai", "test"]).await);
    let models = success(cli.run(&["models"]).await);
    assert!(models.contains("OPENAI_API_KEY (missing)"));
    let out = success(
        run(cli
            .cmd(["models", "--json"])
            .env("OPENAI_API_KEY", "fixture-secret-value"))
        .await,
    );
    assert!(out.contains("OPENAI_API_KEY"));
    assert!(!out.contains("fixture-secret-value"));
}

#[tokio::test]
async fn rejects_reserved_provider_endpoints_on_save_and_use() {
    let cli = Cli::new();
    let url = "http://127.0.0.1:8080/v1";
    for (id, env) in [
        ("openai", "OPENAI_API_KEY"),
        ("anthropic", "ANTHROPIC_API_KEY"),
        ("google", "GEMINI_API_KEY"),
        ("deepseek", "DEEPSEEK_API_KEY"),
        ("openrouter", "OPENROUTER_API_KEY"),
        ("xiaomi", "XIAOMI_API_KEY"),
        ("meta", "META_API_KEY"),
    ] {
        let out = cli
            .run(&["use", id, "test", "--wire", "chat", "--endpoint", url])
            .await;
        assert!(!out.status.success());
        assert!(String::from_utf8(out.stderr).unwrap().contains("reserved"));
        let out = cli
            .run(&[
                "use",
                "local",
                "test",
                "--wire",
                "chat",
                "--endpoint",
                url,
                "--api-key-env",
                env,
            ])
            .await;
        assert!(!out.status.success());
    }
    assert!(!cli.home().join("config.json").exists());

    cli.use_local(url).await;
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["providers"][0]["id"] = json!("openai");
    cfg["default_model"] = json!("openai/test");
    fs::write(path, cfg.to_string()).unwrap();
    let out = run(cli
        .cmd(["--no-session", "-p", "fix"])
        .env("OPENAI_API_KEY", "fixture-secret-value"))
    .await;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("reserved"));
    assert!(!err.contains("fixture-secret-value"));
}

struct Pipe {
    child: Child,
    tx: ChildStdin,
    rx: BufReader<ChildStdout>,
}

impl Pipe {
    fn spawn(cli: &Cli, args: &[&str]) -> Self {
        let mut child = cli
            .cmd(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let tx = child.stdin.take().unwrap();
        let rx = BufReader::new(child.stdout.take().unwrap());
        Self { child, tx, rx }
    }

    async fn send(&mut self, val: &Value) {
        let buf = format!("{val}\n");
        timeout(WAIT, self.tx.write_all(buf.as_bytes()))
            .await
            .unwrap()
            .unwrap();
    }

    async fn request(&mut self, val: Value) -> Value {
        self.send(&val).await;
        let mut line = String::new();
        timeout(WAIT, self.rx.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let reply = decode(&line);
        assert_eq!(reply["id"], val["id"]);
        reply
    }

    async fn finish(self) {
        drop(self.tx);
        let out = timeout(WAIT, self.child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        success(out);
    }
}

#[tokio::test]
async fn rpc_pipes_and_detached_inspect_while_writer_is_held() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:8080/v1").await;
    let mut rpc = Pipe::spawn(&cli, &["rpc", "--session", "rpc.db"]);
    assert_eq!(
        rpc.request(json!({"id":"status","cmd":"status"})).await["rev"],
        0
    );
    let set = |level| json!({"id":"set","cmd":"set_thinking","effort":level});
    assert_eq!(rpc.request(set("high")).await["type"], "thinking_set");
    assert_eq!(rpc.request(set("max")).await["type"], "error");
    assert_eq!(
        rpc.request(json!({"id":"status","cmd":"status"})).await["effort"],
        "high"
    );
    assert_eq!(
        rpc.request(json!({"id":"reset","cmd":"set_thinking","effort":null}))
            .await["type"],
        "thinking_set"
    );
    fs::write(cli.home().join("config.json"), b"{broken").unwrap();
    let out = success(cli.run(&["inspect", "rpc.db", "--json"]).await);
    assert_eq!(decode(&out)["entries"], json!([]));
    let reply = rpc
        .request(json!({"id":"close","cmd":"close","mode":"stop_and_join"}))
        .await;
    assert_eq!(reply["type"], "closed");
    rpc.finish().await;
}

#[tokio::test]
async fn acp_pipes_open_saved_and_memory_sessions() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:8080/v1").await;
    for saved in [true, false] {
        let args: &[_] = if saved {
            &["acp"]
        } else {
            &["--no-session", "acp"]
        };
        let mut acp = Pipe::spawn(&cli, args);
        let init = acp
            .request(json!({
                "jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"protocolVersion":1}
            }))
            .await;
        assert_eq!(init["result"]["protocolVersion"], 1);
        assert_eq!(init["result"]["agentCapabilities"]["loadSession"], saved);
        let new = acp
            .request(json!({
                "jsonrpc":"2.0", "id":2, "method":"session/new",
                "params":{"cwd":cli.path(), "mcpServers":[]}
            }))
            .await;
        let id = new["result"]["sessionId"].as_str().unwrap();
        assert_eq!(
            cli.home()
                .join("sessions")
                .join(id)
                .join("journal.db")
                .exists(),
            saved
        );
        acp.finish().await;
    }
}
