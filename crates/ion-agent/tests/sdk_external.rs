//! Out-of-workspace Rust SDK consumption probes (W1-3).
//!
//! Two shapes, because `cargo check` alone proves consumption but not behavior:
//! a generated external crate is path-checked offline against `ion-agent`
//! with the workspace lock, while in-process `ScriptedProvider` tests drive
//! the same Tier-1/Tier-2 flows through the public API only.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use ion_agent::{
    Admission, ContentPart, MachineError, Message, ModelId, ModelRef, ProviderId, RequestKey,
    Response, Role, Runtime, RuntimeError, ScriptedProvider, StopReason, TurnOutcome, Usage,
};
use tempfile::tempdir;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn model() -> ModelRef {
    ModelRef {
        provider: ProviderId("script".into()),
        model: ModelId("probe".into()),
    }
}

fn say(text: &str) -> Response {
    Response {
        parts: vec![ContentPart::Text(text.into())],
        stop: StopReason::EndTurn,
        usage: Some(Usage {
            input: 3,
            output: 1,
            ..Usage::default()
        }),
        response_id: None,
    }
}

fn input(text: &str) -> Message {
    Message {
        role: Role::User,
        parts: vec![ContentPart::Text(text.into())],
    }
}

#[tokio::test]
async fn tier1_prompt_and_tier2_keyed_submission_via_public_api() {
    // Tier-1: builder → open_memory → prompt → close.
    let script = Arc::new(ScriptedProvider::new([say("hello from the sdk")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let session = rt.open_memory().await.unwrap();
    let summary = session.prompt("hi").await.unwrap();
    assert_eq!(summary.text, "hello from the sdk");
    assert_eq!(summary.outcome, TurnOutcome::Completed);
    let report = session.close().await.unwrap();
    assert!(report.cleanup_errors.is_empty());
    assert_eq!(script.requests().len(), 1);

    // Tier-2: keyed admission retries resolve to the committed receipt, and
    // a changed input under the same key conflicts without a second dispatch.
    let script = Arc::new(ScriptedProvider::new([say("once")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let session = rt.open_memory().await.unwrap();
    let key = RequestKey("sdk-probe".into());
    let started = session
        .submit_keyed(key.clone(), input("hello"))
        .await
        .unwrap();
    let settled = session.wait(started.turn()).await.unwrap();
    assert_eq!(settled.text, "once");
    let replayed = session
        .submit_keyed(key.clone(), input("hello"))
        .await
        .unwrap();
    assert!(matches!(
        replayed,
        Admission::Existing { receipt: rec, .. } if rec.turn == started.turn()
            && rec.ended == Some(TurnOutcome::Completed)
    ));
    assert!(matches!(
        session.submit_keyed(key, input("changed")).await,
        Err(RuntimeError::Machine(MachineError::KeyConflict(_)))
    ));
    assert_eq!(script.requests().len(), 1);
    session.close().await.unwrap();
}

#[tokio::test]
async fn shared_clients_reconcile_a_lost_receipt_and_cannot_retain_the_writer() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("shared.db");
    let provider = Arc::new(ScriptedProvider::new([say("first"), say("second")]));
    let rt = Runtime::builder(provider.clone(), model()).build().unwrap();
    let owner = rt.open_new(&path).await.unwrap();
    let a = owner.client();
    let b = owner.client();
    let key = RequestKey("lost-ack".into());
    let retry = key.clone();
    tokio::spawn(async move {
        drop(a.submit_keyed(key, input("one")).await.unwrap());
    })
    .await
    .unwrap();
    let admission = b.submit_keyed(retry, input("one")).await.unwrap();
    assert!(matches!(admission, Admission::Existing { .. }));
    assert_eq!(b.wait_task(admission.turn()).await.unwrap().text, "first");
    assert_eq!(b.prompt("two").await.unwrap().text, "second");
    assert_eq!(provider.requests().len(), 2);
    let head = b.revision().await.unwrap();
    owner.close().await.unwrap();
    let reopened = rt.open_existing(&path).await.unwrap();
    assert_eq!(reopened.revision().await.unwrap(), head);
    assert!(matches!(b.prompt("late").await, Err(RuntimeError::Closed)));
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn direct_tools_and_prompt_follow_policy_across_catalog_changes() {
    use ion_agent::{Tool, ToolCatalog, ToolOutput, ToolSpec, fn_tool};
    use serde_json::{Value, json};

    let spec = |name: &str| ToolSpec {
        name: name.into(),
        description: String::new(),
        schema: json!({"type": "object"}),
    };
    let policy = ion_agent::Policy {
        permissions: ion_agent::HostPermissions::Seatbelt,
        worktree: false,
    };
    let provider = Arc::new(ScriptedProvider::new([
        say("initial"),
        say("staged"),
        say("reloaded"),
    ]));
    let allowed: Arc<dyn Tool> = Arc::new(
        fn_tool(spec("allowed"), |_: Value, _| async {
            Ok(ToolOutput::default())
        })
        .with_execution_policy(policy.clone()),
    );
    let blocked: Arc<dyn Tool> = Arc::new(fn_tool(spec("blocked"), |_: Value, _| async {
        panic!("unsupported tool must not execute")
    }));
    let catalog = ToolCatalog::new([allowed, blocked.clone()]).unwrap();
    let profile = Runtime::builder(provider.clone(), model())
        .catalog(catalog.clone())
        .reserve_tool(spec("reserved"))
        .policy(policy)
        .build_profile()
        .unwrap()
        .with_workspace_prompt(|_| {
            Ok(|tools: ion_agent::ToolSurface<'_>| {
                assert!(tools.nested("allowed").next().is_none());
                assert!(tools.nested("parent").eq(tools.direct()));
                assert!(tools.nested_spec("parent", "blocked").is_none());
                assert!(tools.nested_spec("parent", "reserved").is_none());
                tools
                    .direct()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            })
        })
        .unwrap();
    assert!(profile.system().eq(["allowed"]));
    let rt = Runtime::new(profile);
    let s = rt.open_memory().await.unwrap();
    s.prompt("initial").await.unwrap();
    s.stage_tools(catalog.clone());
    s.prompt("staged").await.unwrap();
    let mut reloaded = rt.profile().as_ref().clone();
    reloaded.tools = catalog;
    s.reload_profile(Arc::new(reloaded)).await.unwrap();
    s.prompt("reloaded").await.unwrap();
    for req in provider.requests() {
        assert_eq!(req.tools, [spec("allowed")]);
        assert_eq!(req.system, ["allowed"]);
    }
    assert!(s.catalog().active().specs().eq([&spec("allowed")]));
    assert!(s.set_tool_enabled(blocked, true).await.is_err());
    s.close().await.unwrap();
}

const PROBE_MAIN: &str = r#"
use ion_agent::{
    Admission, ContentPart, Message, ModelId, ModelRef, ProviderId, RequestKey, Response, Role,
    Runtime, RuntimeError, ScriptedProvider, StopReason, Usage, TurnOutcome, Notice,
    ModelProvider, Request, StreamFuture,
};

fn model() -> ModelRef {
    ModelRef {
        provider: ProviderId("script".into()),
        model: ModelId("probe".into()),
    }
}

fn reply(text: &str) -> Response {
    Response {
        parts: vec![ContentPart::Text(text.into())],
        stop: StopReason::EndTurn,
        usage: Some(Usage {
            input: 1,
            output: 1,
            ..Usage::default()
        }),
        response_id: None,
    }
}

async fn tier1() -> Result<(), RuntimeError> {
    let rt = Runtime::builder(ScriptedProvider::new([reply("ok")]), model()).build()?;
    let session = rt.open_memory().await?;
    let summary = session.prompt("hello").await?;
    println!("tier1: {}", summary.text);
    let report = session.close().await?;
    println!("tier1 cleanup errors: {}", report.cleanup_errors.len());
    Ok(())
}

async fn tier2() -> Result<(), RuntimeError> {
    let rt = Runtime::builder(ScriptedProvider::new([reply("once")]), model()).build()?;
    let session = rt.open_memory().await?;
    let key = RequestKey("probe-key".into());
    let input = Message {
        role: Role::User,
        parts: vec![ContentPart::Text("hello".into())],
    };
    let client: std::sync::Arc<ion_agent::SessionClient> = session.client();
    let admission = client.submit_keyed(key, input).await?;
    let turn = admission.turn();
    match admission {
        Admission::Started(run) => println!("tier2: started turn {:?}", run.turn()),
        Admission::Steered(_) => unreachable!("a prompt cannot steer"),
        Admission::Existing { receipt, .. } => println!("tier2: existing turn {:?}", receipt.turn),
    }
    assert_eq!(client.wait_task(turn).await?.outcome, TurnOutcome::Completed);
    assert!(session.close().await?.cleanup_errors.is_empty());
    assert!(matches!(client.status().await, Err(RuntimeError::Closed)));
    Ok(())
}

struct Waiting;
impl ModelProvider for Waiting {
    fn stream(&self, _: std::sync::Arc<Request>) -> StreamFuture<'_> {
        Box::pin(std::future::pending())
    }
}

async fn interrupt() -> Result<(), RuntimeError> {
    let rt = Runtime::builder(Waiting, model()).build()?;
    let session = rt.open_memory().await?;
    let mut obs = session.observe();
    let run = session.submit(Message {
        role: Role::User,
        parts: vec![ContentPart::Text("stop me".into())],
    }).await?;
    assert!(matches!(obs.recv().await, Some(Notice::Committed(_))));
    assert!(run.request_stop().await?);
    assert_eq!(run.wait().await?.outcome, TurnOutcome::Stopped);
    assert!(session.close().await?.cleanup_errors.is_empty());
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), RuntimeError> {
    tier1().await?;
    tier2().await?;
    interrupt().await?;
    let rt = Runtime::builder(ScriptedProvider::new([reply("done")]), model()).build()?;
    let session = rt.open_memory().await?;
    let mut feed = session.follow(ion_agent::Seq(0));
    let run = session
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Text("run".into())],
        })
        .await?;
    let _event = feed.next().await?;
    let _summary = run.wait().await?;
    session.close().await?;
    Ok(())
}
"#;

// `code-mode` is an `ion-harness` feature; a path dep on `ion-agent` alone
// keeps it off by construction, and the probe uses default features only.
#[test]
fn generated_external_crate_checks_offline_against_path_dep() {
    let tmp = tempdir().unwrap();
    let probe = tmp.path().join("probe");
    fs::create_dir_all(probe.join("src")).unwrap();

    let runtime = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    let manifest = format!(
        r#"[package]
name = "sdk-probe"
version = "0.0.0"
edition = "2024"

[dependencies]
ion-agent = {{ path = "{}" }}
tokio = {{ version = "1.53.3", features = ["macros", "rt-multi-thread"] }}
"#,
        runtime.display()
    );
    fs::write(probe.join("Cargo.toml"), manifest).unwrap();
    fs::write(probe.join("src/main.rs"), PROBE_MAIN).unwrap();
    fs::copy(
        workspace_root().join("Cargo.lock"),
        probe.join("Cargo.lock"),
    )
    .unwrap();
    fs::copy(
        workspace_root().join("rust-toolchain.toml"),
        probe.join("rust-toolchain.toml"),
    )
    .unwrap();

    let out = Command::new("cargo")
        .args(["check", "--offline"])
        .current_dir(&probe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cargo check failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn runtime_production_tree_has_no_coding_os_ui_proto_creep() {
    let out = Command::new(env!("CARGO"))
        .current_dir(workspace_root())
        .args([
            "tree",
            "--locked",
            "--offline",
            "-p",
            "ion-agent",
            "--edges",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8(out.stdout).unwrap();
    let names = tree.lines().filter_map(|row| row.split_whitespace().next());
    assert!(names.clone().any(|name| name == "ion-session"));
    let creep: Vec<_> = names
        .filter(|name| {
            matches!(
                *name,
                "ion-harness"
                    | "ion"
                    | "ion-tui"
                    | "nix"
                    | "similar"
                    | "tempfile"
                    | "rmcp"
                    | "monty"
                    | "mcp"
            ) || name.starts_with("monty-")
                || name.starts_with("mcp-")
        })
        .collect();
    assert!(
        creep.is_empty(),
        "dependency creep in ion-agent tree: {creep:?}"
    );
}
