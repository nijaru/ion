//! Out-of-workspace Rust SDK consumption probes (W1-3).
//!
//! Two shapes, because `cargo check` alone proves consumption but not behavior:
//! a generated external crate is path-checked offline against `ion-runtime`
//! with the workspace lock, while in-process `ScriptedProvider` tests drive
//! the same Tier-1/Tier-2 flows through the public API only.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use ion_runtime::{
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

const PROBE_MAIN: &str = r#"
use ion_runtime::{
    Admission, ContentPart, Message, ModelId, ModelRef, ProviderId, RequestKey, Response, Role,
    Runtime, RuntimeError, ScriptedProvider, StopReason, Usage,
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
    match session.submit_keyed(key, input).await? {
        Admission::Started(turn) => println!("tier2: started turn {turn:?}"),
        Admission::Existing { receipt, .. } => println!("tier2: existing turn {:?}", receipt.turn),
    }
    let report = session.close().await?;
    println!("tier2 cleanup errors: {}", report.cleanup_errors.len());
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), RuntimeError> {
    tier1().await?;
    tier2().await?;
    let rt = Runtime::builder(ScriptedProvider::new([reply("done")]), model()).build()?;
    let mut agent = ion_runtime::Agent::memory(&rt).await?;
    let mut feed = agent.follow(ion_runtime::Seq(0));
    agent.start(ion_runtime::Input::text("run"))?;
    let _event = feed.next().await?;
    let _outcome = agent.join().await?;
    agent.close().await?;
    Ok(())
}
"#;

// `code-mode` is an `ion-coding` feature; a path dep on `ion-runtime` alone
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
ion-runtime = {{ path = "{}" }}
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

fn manifest_section(manifest: &str, section: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut in_section = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line == format!("[{section}]");
            continue;
        }
        if in_section && let Some((key, _)) = line.split_once('=') {
            // Keys are bare names or `name.workspace = true`.
            let key = key.split('.').next().unwrap_or(key).trim();
            if !key.is_empty() && !key.starts_with('#') {
                keys.push(key.to_string());
            }
        }
    }
    keys
}

fn lock_graph(lock: &str) -> HashMap<String, Vec<String>> {
    let mut graph: HashMap<String, Vec<String>> = HashMap::new();
    for block in lock.split("[[package]]").skip(1) {
        let mut name = None;
        let mut deps = Vec::new();
        let mut in_deps = false;
        for line in block.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("name = ") {
                name = Some(rest.trim_matches('"').to_string());
            } else if line.starts_with("dependencies = [") {
                in_deps = true;
            } else if in_deps {
                if line == "]" {
                    in_deps = false;
                    continue;
                }
                let entry = line.trim_matches(',').trim_matches('"');
                // Entries are bare names or "name semver"; drop any version.
                let entry = match entry.rfind(" (") {
                    Some(i) => &entry[..i],
                    None => entry,
                };
                let dep = entry
                    .rsplit_once(' ')
                    .filter(|(_, v)| v.starts_with(|c: char| c.is_ascii_digit()))
                    .map_or(entry, |(n, _)| n);
                deps.push(dep.to_string());
            }
        }
        if let Some(name) = name {
            graph.entry(name).or_default().extend(deps);
        }
    }
    graph
}

fn closure(graph: &HashMap<String, Vec<String>>, roots: &[String]) -> HashSet<String> {
    let mut seen: HashSet<String> = roots.iter().cloned().collect();
    let mut stack = roots.to_vec();
    while let Some(name) = stack.pop() {
        for dep in graph.get(&name).into_iter().flatten() {
            if seen.insert(dep.clone()) {
                stack.push(dep.clone());
            }
        }
    }
    seen
}

#[test]
fn runtime_production_tree_has_no_coding_os_ui_proto_creep() {
    let manifest =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    let lock = fs::read_to_string(workspace_root().join("Cargo.lock")).unwrap();
    let roots = manifest_section(&manifest, "dependencies");
    assert!(roots.contains(&"ion-core".to_string()));
    let graph = lock_graph(&lock);
    let tree = closure(&graph, &roots);
    let creep: Vec<&String> = tree
        .iter()
        .filter(|name| {
            [
                "ion-coding",
                "ion-proto",
                "ion-tui",
                "monty",
                "monty-types",
                "monty-alloc",
                "nix",
                "similar",
            ]
            .contains(&name.as_str())
        })
        .collect();
    assert!(
        creep.is_empty(),
        "dependency creep in ion-runtime tree: {creep:?}"
    );
}
