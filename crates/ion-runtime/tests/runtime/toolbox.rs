use std::sync::Arc;

use ion_runtime::{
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
}
