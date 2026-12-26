use std::sync::Arc;

use ion_agent::{
    Entry, Runtime, ScriptedProvider, Seq, Tool, ToolCatalog, ToolOutput, ToolStatus, fn_tool,
};
use serde_json::{Value, json};

use super::{call, calls, extensions::spec, model, say};

#[tokio::test]
async fn portable_calls_follow_frozen_authority_not_previous_discovery() {
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![call("off", "toolbox", json!({}))]),
        say("off"),
        calls(vec![
            call("list", "toolbox", json!({})),
            call("schema", "toolbox", json!({"name":"optional"})),
            call("bypass", "optional", json!({"n":1})),
            call(
                "wrong",
                "toolbox",
                json!({"name":"optional","args":{"n":"x"}}),
            ),
            call("core", "toolbox", json!({"name":"read","args":{}})),
            call("run", "toolbox", json!({"name":"optional","args":{"n":2}})),
        ]),
        say("on"),
        calls(vec![
            call(
                "stale",
                "toolbox",
                json!({"name":"optional","args":{"n":3}}),
            ),
            call("hidden", "toolbox", json!({"name":"optional"})),
            call("again", "toolbox", json!({})),
        ]),
        say("off again"),
    ]));
    let mut optional = spec("optional");
    optional.schema =
        json!({"type":"object","properties":{"n":{"type":"integer"}},"required":["n"]});
    let tool = Arc::new(fn_tool(optional.clone(), |v: Value, _| async move {
        Ok(ToolOutput {
            model_view: v["n"].to_string(),
            ..Default::default()
        })
    }));
    let read: Arc<dyn Tool> = Arc::new(fn_tool(spec("read"), |_: Value, _| async {
        Ok(ToolOutput::default())
    }));
    let catalog = ToolCatalog::new([read])
        .unwrap()
        .with_toolbox(None)
        .unwrap();
    let rt = Runtime::builder(p.clone(), model())
        .catalog(catalog)
        .reserve_tool(optional.clone())
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("portable.db");
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("off").await.unwrap();
    s.set_tool_enabled(tool, true).await.unwrap();
    s.prompt("on").await.unwrap();
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    s.prompt("off again").await.unwrap();
    let records = s.page(Seq(0), 128).await.unwrap();
    s.close().await.unwrap();

    let reqs = p.requests();
    assert_eq!(reqs.len(), 6);
    assert_eq!(
        reqs[0]
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["read", "toolbox"]
    );
    for req in &reqs {
        assert_eq!(req.tools, reqs[0].tools);
        assert!(req.inactive_tools.is_empty());
    }
    let mut children = vec![];
    let mut results = std::collections::HashMap::new();
    for r in &records {
        match &r.entry {
            Entry::ToolIntent { tool, .. } => assert_eq!(tool, "toolbox"),
            Entry::ChildToolIntent { tool, args, .. } => {
                children.push((tool.as_str(), args.clone()))
            }
            Entry::ToolResult {
                call_id,
                status,
                model_view,
                ..
            } => {
                results.insert(call_id.as_str(), (*status, model_view.as_str()));
            }
            _ => {}
        }
    }
    assert_eq!(children, [("optional", json!({"n":2}))]);
    let output = |id: &str| serde_json::from_str::<Value>(results[id].1).unwrap();
    assert_eq!(output("off")["tools"], json!([]));
    assert_eq!(output("list")["tools"], json!(["optional"]));
    assert_eq!(output("schema"), json!(optional));
    assert_eq!(output("again"), output("off"));
    assert_eq!(results["run"], (ToolStatus::Ok, "2"));
    for id in ["wrong", "core", "bypass", "stale", "hidden"] {
        assert_eq!(results[id].0, ToolStatus::Error, "{id}");
    }
    assert!(results["bypass"].1.contains("toolbox"));
    assert!(results["bypass"].1.contains("name and args"));
    assert!(results["core"].1.contains("call it directly"));
    assert!(results["stale"].1.contains("list"));
}

#[tokio::test]
async fn toolbox_pages_filtered_names_past_the_first_128() {
    let names = (0..130).map(|i| {
        if i == 0 {
            "mcp__extra".into()
        } else {
            format!("mcp__item{i:03}")
        }
    });
    let pages = pages(names, 128).await;
    assert_eq!(pages[0]["next_offset"], 128);
    assert_eq!(
        pages[1],
        json!({"tools":["mcp__item129"],"truncated":false})
    );
}

#[tokio::test]
async fn toolbox_pages_past_an_oversized_name() {
    let names = [
        format!("mcp__item_a{}", "x".repeat(25 * 1024)),
        "mcp__item_b".into(),
    ];
    let pages = pages(names, 1).await;
    assert_eq!(
        pages[0],
        json!({"tools":[],"truncated":true,"next_offset":1,"omitted_oversized":1})
    );
    assert_eq!(pages[1], json!({"tools":["mcp__item_b"],"truncated":false}));
}

async fn pages(names: impl IntoIterator<Item = String>, offset: usize) -> Vec<Value> {
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("first", "toolbox", json!({"query":"ITEM"})),
            call("last", "toolbox", json!({"query":"ITEM", "offset":offset})),
        ]),
        say("done"),
    ]));
    let tools = names.into_iter().map(|name| {
        Arc::new(fn_tool(spec(&name), |_: Value, _| async {
            Ok(ToolOutput::default())
        })) as Arc<dyn Tool>
    });
    let catalog = ToolCatalog::new(tools)
        .unwrap()
        .with_toolbox(Some("mcp__"))
        .unwrap();
    let rt = Runtime::builder(p, model())
        .catalog(catalog)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("list").await.unwrap();
    let records = s.page(Seq(0), 64).await.unwrap();
    s.close().await.unwrap();
    let pages: Vec<Value> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::ToolResult { model_view, .. } => Some(serde_json::from_str(model_view).unwrap()),
            _ => None,
        })
        .collect();
    pages
}

#[tokio::test]
async fn direct_tools_and_prompt_follow_policy_across_catalog_changes() {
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
        .policy(policy)
        .build_profile()
        .unwrap()
        .with_workspace_prompt(|_| {
            Ok(|tools: &ToolCatalog| {
                tools
                    .specs()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            })
        })
        .unwrap();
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
        assert_eq!(
            req.tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["allowed"]
        );
        assert_eq!(req.system, ["allowed"]);
    }
    assert_eq!(
        s.catalog()
            .active()
            .specs()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>(),
        ["allowed"]
    );
    assert!(s.set_tool_enabled(blocked, true).await.is_err());
    s.close().await.unwrap();
}

#[tokio::test]
async fn toolbox_filters_and_enforces_execution_policy_on_nested_tools() {
    let policy = ion_agent::Policy {
        permissions: ion_agent::HostPermissions::Seatbelt,
        worktree: false,
    };
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("list", "toolbox", json!({})),
            call("run_ok", "toolbox", json!({"name":"mcp__ok","args":{}})),
            call(
                "run_blocked",
                "toolbox",
                json!({"name":"mcp__blocked","args":{}}),
            ),
            call("schema_blocked", "toolbox", json!({"name":"mcp__blocked"})),
        ]),
        say("done"),
    ]));
    let ok_tool: Arc<dyn Tool> = Arc::new(
        fn_tool(spec("mcp__ok"), |_: Value, _| async {
            Ok(ToolOutput {
                model_view: "allowed".into(),
                ..Default::default()
            })
        })
        .with_execution_policy(policy.clone()),
    );
    let blocked_tool: Arc<dyn Tool> =
        Arc::new(fn_tool(spec("mcp__blocked"), |_: Value, _| async {
            panic!("unsupported nested tool must not execute")
        }));
    let catalog = ToolCatalog::new([ok_tool, blocked_tool])
        .unwrap()
        .with_toolbox(Some("mcp__"))
        .unwrap();
    let rt = Runtime::builder(p, model())
        .catalog(catalog)
        .policy(policy)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("sandboxed").await.unwrap();
    let records = s.page(Seq(0), 64).await.unwrap();
    s.close().await.unwrap();

    let mut results = std::collections::HashMap::new();
    for r in &records {
        if let Entry::ToolResult {
            call_id,
            status,
            model_view,
            ..
        } = &r.entry
        {
            results.insert(call_id.as_str(), (*status, model_view.as_str()));
        }
    }
    assert_eq!(
        serde_json::from_str::<Value>(results["list"].1).unwrap()["tools"],
        json!(["mcp__ok"])
    );
    assert_eq!(results["run_ok"], (ToolStatus::Ok, "allowed"));
    assert_eq!(results["run_blocked"].0, ToolStatus::Error);
    assert_eq!(results["schema_blocked"].0, ToolStatus::Error);
}
