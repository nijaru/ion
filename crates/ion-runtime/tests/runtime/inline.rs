use std::sync::Arc;

use ion_runtime::{
    CompactOutcome, CompactionPolicy, Entry, ModelProvider, Request, Runtime, ScriptedProvider,
    Seq, StreamFuture, ToolCatalog, ToolStatus, WireFormat,
};
use serde_json::json;
use tempfile::tempdir;

use super::{call, calls, extensions::unit, model, say};

struct Masked(WireFormat, ScriptedProvider);

impl ModelProvider for Masked {
    fn wire_format(&self) -> Option<WireFormat> {
        Some(self.0)
    }
    fn supports_inline_settings(&self, model: &str) -> bool {
        matches!(model, "claude-opus-5-5" | "gpt-6.2-sol")
    }
    fn supports_tool_mask(&self, _: &str) -> bool {
        true
    }
    fn replay_scope(&self) -> Option<ion_wire::ReplayScope> {
        Some(ion_wire::ReplayScope::new("native", None))
    }
    fn stream(&self, req: Request) -> StreamFuture<'_> {
        self.1.stream(req)
    }
}

#[tokio::test]
async fn native_masks_keep_dynamic_names_in_the_toolbox() {
    for api in [WireFormat::Responses, WireFormat::Gemini] {
        let p = Arc::new(Masked(
            api,
            ScriptedProvider::new([
                say("before"),
                calls(vec![
                    call("direct", "mcp__lookup", json!({})),
                    call("nested", "toolbox", json!({"name":"mcp__lookup","args":{}})),
                ]),
                say("after"),
                calls(vec![call("reserved", "optional", json!({}))]),
                say("enabled"),
            ]),
        ));
        let mut target = model();
        if api == WireFormat::Responses {
            target.model.0 = "gpt-6.2-sol".into();
        }
        let optional = unit("optional");
        let catalog = ToolCatalog::new([unit("read")])
            .unwrap()
            .with_toolbox(Some("mcp__"))
            .unwrap();
        let rt = Runtime::builder(p.clone(), target)
            .catalog(catalog)
            .reserve_tool(optional.spec())
            .build()
            .unwrap();
        let s = rt.open_memory().await.unwrap();
        s.prompt("before").await.unwrap();
        // A nested name outside Gemini's declaration limits must not disable VALIDATED.
        let long = format!("mcp__{}", "a".repeat(64));
        s.catalog()
            .extend(vec![unit("mcp__lookup"), unit(&long)])
            .unwrap();
        s.prompt("after").await.unwrap();
        s.set_tool_enabled(optional, true).await.unwrap();
        s.prompt("enable").await.unwrap();
        let records = s.page(Seq(0), 128).await.unwrap();
        s.close().await.unwrap();
        let reqs = p.1.requests();
        assert_eq!(reqs.len(), 5);
        let encode = match api {
            WireFormat::Gemini => ion_wire::codec::gemini::encode_request,
            _ => ion_wire::codec::responses::encode_request,
        };
        assert_eq!(reqs[1].inactive_tools, [unit("optional").spec()]);
        assert_eq!(reqs[1].validated_tools, api == WireFormat::Gemini);
        let baseline = encode(&reqs[0]).unwrap();
        for req in &reqs {
            assert_eq!(encode(req).unwrap()["tools"], baseline["tools"]);
        }
        assert!(records.iter().any(
            |r| matches!(&r.entry, Entry::ChildToolIntent { tool, .. } if tool == "mcp__lookup")
        ));
        let direct: Vec<_> = records
            .iter()
            .filter_map(|r| match &r.entry {
                Entry::ToolIntent { tool, .. } => Some(tool.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(direct, ["toolbox", "optional"]);
    }
}

#[tokio::test]
async fn gemini_toggles_only_the_allowlist_across_reopen() {
    let p = Arc::new(Masked(
        WireFormat::Gemini,
        ScriptedProvider::new([
            say("off"),
            say("on"),
            calls(vec![call("stale", "optional", json!({}))]),
            say("denied"),
        ]),
    ));
    let optional = unit("optional");
    let rt = Runtime::builder(p.clone(), model())
        .catalog(
            ToolCatalog::new([unit("regular")])
                .unwrap()
                .with_toolbox(None)
                .unwrap(),
        )
        .reserve_tool(optional.spec())
        .build()
        .unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("gemini.db");
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("off").await.unwrap();
    s.set_tool_enabled(optional, true).await.unwrap();
    s.prompt("on").await.unwrap();
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    s.prompt("off again").await.unwrap();
    let records = s.page(Seq(0), 64).await.unwrap();
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::ToolResult { call_id, status: ToolStatus::Error, .. } if call_id == "stale")));
    assert!(
        !records
            .iter()
            .any(|r| matches!(r.entry, Entry::ToolIntent { .. }))
    );
    s.close().await.unwrap();
    let bodies: Vec<_> =
        p.1.requests()
            .iter()
            .map(|r| ion_wire::codec::gemini::encode_request(r).unwrap())
            .collect();
    assert_eq!(bodies.len(), 4);
    let declarations = &bodies[0]["tools"][0]["functionDeclarations"];
    assert_eq!(declarations.as_array().unwrap().len(), 2);
    assert_eq!(declarations[0]["name"], "optional");
    assert_eq!(declarations[1]["name"], "regular");
    for (i, body) in bodies.iter().enumerate() {
        assert_eq!(body["tools"], bodies[0]["tools"]);
        let allowed = if i == 1 {
            vec!["optional", "regular"]
        } else {
            vec!["regular"]
        };
        assert_eq!(
            body["toolConfig"]["functionCallingConfig"],
            json!({"mode":"VALIDATED","allowedFunctionNames":allowed})
        );
    }
}

#[tokio::test]
async fn responses_rebase_once_for_masks_and_top_level_replacements() {
    use ion_runtime::{ToolOutput, fn_tool};
    use ion_wire::codec::responses::encode_request;
    let p = Arc::new(Masked(
        WireFormat::Responses,
        ScriptedProvider::new(["start", "inline", "masked", "active", "replace", "later"].map(say)),
    ));
    let mut target = model();
    target.model.0 = "gpt-6.2-sol".into();
    let tool = unit("optional");
    let rt = Runtime::builder(p.clone(), target)
        .tools(vec![unit("read"), tool.clone()])
        .reserve_tool(tool.spec())
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("start").await.unwrap();
    s.catalog().extend(vec![unit("first")]).unwrap();
    s.prompt("add").await.unwrap();
    s.set_tool_enabled(tool.clone(), false).await.unwrap();
    s.prompt("mask").await.unwrap();
    s.set_tool_enabled(tool.clone(), true).await.unwrap();
    s.prompt("active").await.unwrap();
    let mut spec = super::extensions::spec("first");
    spec.description = "replacement".into();
    let updated = Arc::new(fn_tool(spec, |_: serde_json::Value, _| async {
        Ok(ToolOutput::default())
    }));
    s.stage_tools(ToolCatalog::new([unit("read"), tool, updated]).unwrap());
    s.prompt("replace").await.unwrap();
    s.catalog().extend(vec![unit("second")]).unwrap();
    s.prompt("another").await.unwrap();
    s.close().await.unwrap();
    let reqs = p.1.requests();
    let bodies: Vec<_> = reqs.iter().map(|r| encode_request(r).unwrap()).collect();
    assert_eq!(bodies[0]["tools"], bodies[1]["tools"]);
    assert_eq!(bodies[2]["tools"], bodies[3]["tools"]);
    assert_eq!(bodies[2]["tool_choice"]["type"], "allowed_tools");
    assert_eq!(bodies[2]["tool_choice"]["tools"][0]["name"], "first");
    assert_eq!(bodies[4]["tools"][0]["description"], "replacement");
    assert_eq!(bodies[4]["tools"], bodies[5]["tools"]);
    for req in &reqs[2..5] {
        assert!(req.tool_history.as_ref().unwrap().is_empty());
    }
    assert_eq!(reqs[5].tool_history.as_ref().unwrap()[0].added, ["second"]);
}

#[tokio::test]
async fn responses_append_discovery_and_replacement_then_rebase_on_removal() {
    use ion_runtime::{ToolOutput, fn_tool};
    use ion_wire::codec::responses::encode_request;
    let p = Arc::new(Masked(
        WireFormat::Responses,
        ScriptedProvider::new(
            ["first", "added", "changed", "reopened", "removed", "later"].map(say),
        ),
    ));
    let mut target = model();
    target.model.0 = "gpt-6.2-sol".into();
    let runtime = |tools| {
        Runtime::builder(p.clone(), target.clone())
            .tools(tools)
            .build()
            .unwrap()
    };
    let dir = tempdir().unwrap();
    let path = dir.path().join("tools.db");
    let s = runtime(vec![unit("read")]).open_new(&path).await.unwrap();
    s.prompt("start").await.unwrap();
    s.catalog().extend(vec![unit("lookup")]).unwrap();
    s.prompt("add").await.unwrap();
    let mut spec = super::extensions::spec("lookup");
    spec.description = "new definition".into();
    let updated = Arc::new(fn_tool(spec, |_: serde_json::Value, _| async {
        Ok(ToolOutput::default())
    }));
    s.stage_tools(ToolCatalog::new([unit("read"), updated.clone()]).unwrap());
    s.prompt("replace").await.unwrap();
    s.close().await.unwrap();
    let s = runtime(vec![unit("read"), updated])
        .open_existing(&path)
        .await
        .unwrap();
    s.prompt("reopen").await.unwrap();
    s.stage_tools(ToolCatalog::new([unit("read")]).unwrap());
    s.prompt("remove").await.unwrap();
    s.prompt("again").await.unwrap();
    s.close().await.unwrap();
    let bodies: Vec<_> =
        p.1.requests()
            .iter()
            .map(|r| encode_request(r).unwrap())
            .collect();
    assert_eq!(bodies.len(), 6);
    for b in &bodies {
        assert_eq!(b["tools"], bodies[0]["tools"]);
        assert_eq!(b["prompt_cache_key"], bodies[0]["prompt_cache_key"]);
    }
    for (a, b) in [(0, 1), (1, 2), (2, 3), (4, 5)] {
        assert!(
            bodies[b]["input"]
                .as_array()
                .unwrap()
                .starts_with(bodies[a]["input"].as_array().unwrap())
        );
    }
    let batches: Vec<_> = bodies[3]["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["type"] == "additional_tools")
        .collect();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0]["role"], "developer");
    assert_eq!(batches[0]["tools"][0]["name"], "lookup");
    assert_eq!(batches[0]["tools"][0]["description"], "");
    assert_eq!(batches[1]["tools"][0]["description"], "new definition");
    assert!(!bodies[4]["input"].to_string().contains("additional_tools"));
}

#[tokio::test]
async fn anthropic_waits_for_an_active_declaration_to_anchor_updates() {
    for reserved in [false, true] {
        let p = Arc::new(Masked(
            WireFormat::Anthropic,
            ScriptedProvider::new(["empty", "first", "second", "none", "again"].map(say)),
        ));
        let mut builder = Runtime::builder(p.clone(), model());
        if reserved {
            builder = builder.reserve_tool(unit("first").spec());
        }
        let s = builder.build().unwrap().open_memory().await.unwrap();
        s.prompt("empty").await.unwrap();
        s.catalog().extend(vec![unit("first")]).unwrap();
        s.prompt("first").await.unwrap();
        s.catalog().extend(vec![unit("second")]).unwrap();
        s.prompt("second").await.unwrap();
        s.stage_tools(ToolCatalog::new([]).unwrap());
        s.prompt("none").await.unwrap();
        s.catalog().extend(vec![unit("first")]).unwrap();
        s.prompt("again").await.unwrap();
        s.close().await.unwrap();
        let reqs = p.1.requests();
        let bodies: Vec<_> = reqs
            .iter()
            .map(|r| ion_wire::codec::anthropic::encode_request(r).unwrap())
            .collect();
        assert!(bodies[0].get("tools").is_none());
        assert!(reqs[0].tool_history.is_none());
        let mut fresh = reqs[3].clone();
        fresh.messages.clear();
        assert!(fresh.reset_history(Some(WireFormat::Anthropic)));
        assert!(fresh.tool_history.is_none() && fresh.inactive_tools.is_empty());
        assert_eq!(bodies[1]["tools"][0]["name"], "first");
        assert_eq!(bodies[1]["tools"][1]["defer_loading"], true);
        for b in &bodies[2..] {
            assert_eq!(b["tools"], bodies[1]["tools"]);
        }
        assert_eq!(
            bodies[2]["messages"][5]["content"][0]["tool"]["definition"]["name"],
            "second"
        );
        assert_eq!(
            bodies[3]["messages"][8]["content"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            bodies[4]["messages"][11]["content"][0]["tool"],
            json!({"type":"tool_reference","name":"first"})
        );
    }
}

#[tokio::test]
async fn anthropic_replays_dynamic_definitions_without_restoring_authority() {
    use ion_runtime::{ToolOutput, fn_tool};
    use ion_wire::codec::anthropic::encode_request;

    let p = Arc::new(Masked(
        WireFormat::Anthropic,
        ScriptedProvider::new([
            say("one"),
            say("two"),
            say("three"),
            calls(vec![call("stale", "mcp__lookup", json!({}))]),
            say("denied"),
        ]),
    ));
    let catalog = || {
        ToolCatalog::new([unit("read")])
            .unwrap()
            .with_toolbox(Some("mcp__"))
            .unwrap()
    };
    let rt = Runtime::builder(p.clone(), model())
        .catalog(catalog())
        .reserve_tool(unit("optional").spec())
        .build()
        .unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("dynamic.db");
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("start").await.unwrap();
    s.catalog().extend(vec![unit("mcp__lookup")]).unwrap();
    s.prompt("discovered").await.unwrap();
    let mut spec = super::extensions::spec("mcp__lookup");
    spec.schema =
        json!({"type":"object","required":["query"],"properties":{"query":{"type":"string"}}});
    let updated = Arc::new(fn_tool(spec, |_: serde_json::Value, _| async {
        Ok(ToolOutput::default())
    }));
    s.stage_tools(
        ToolCatalog::new([unit("read"), updated])
            .unwrap()
            .with_toolbox(Some("mcp__"))
            .unwrap(),
    );
    s.prompt("redefined").await.unwrap();
    s.close().await.unwrap();

    let s = rt.open_existing(&path).await.unwrap();
    s.prompt("removed").await.unwrap();
    let records = s.page(Seq(0), 64).await.unwrap();
    assert!(
        !records
            .iter()
            .any(|r| matches!(r.entry, Entry::ToolIntent { .. }))
    );
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::ToolResult { call_id, status: ToolStatus::Error, .. } if call_id == "stale")));
    s.close().await.unwrap();

    let reqs = p.1.requests();
    let bodies: Vec<_> = reqs.iter().map(|r| encode_request(r).unwrap()).collect();
    assert_eq!(bodies.len(), 5);
    for body in &bodies {
        assert_eq!(body["tools"], bodies[0]["tools"]);
        assert_eq!(body["tools"].as_array().unwrap().len(), 2);
    }
    let messages = &bodies[4]["messages"];
    for (i, at) in [(1, 3), (2, 6), (3, 9)] {
        assert_eq!(messages[at], bodies[i]["messages"][at]);
        assert_eq!(messages[at]["role"], "system");
    }
    let first = &messages[3]["content"][0];
    assert_eq!(first["type"], "tool_addition");
    assert_eq!(first["tool"]["type"], "tool_definition");
    assert_eq!(first["tool"]["definition"]["name"], "mcp__lookup");
    assert!(
        first["tool"]["definition"]["input_schema"]
            .get("required")
            .is_none()
    );
    assert_eq!(messages[6]["content"].as_array().unwrap().len(), 1);
    assert_eq!(
        messages[6]["content"][0]["tool"]["definition"]["input_schema"]["required"],
        json!(["query"])
    );
    assert_eq!(
        messages[9]["content"][0],
        json!({"type":"tool_removal","tool":{"type":"tool_reference","name":"mcp__lookup"}})
    );
}

#[tokio::test]
async fn anthropic_replays_combined_settings_and_tool_changes() {
    use ion_wire::{Effort, codec::anthropic::encode_request};
    let p = Arc::new(Masked(
        WireFormat::Anthropic,
        ScriptedProvider::new(["one", "two", "three", "four", "five"].map(say)),
    ));
    let mut target = model();
    target.model.0 = "claude-opus-5-5".into();
    let tool = unit("optional");
    let rt = Runtime::builder(p.clone(), target)
        .system(vec!["initial".into()])
        .effort(Effort::Low)
        .tools(vec![unit("read")])
        .reserve_tool(tool.spec())
        .build()
        .unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("settings.db");
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("first").await.unwrap();
    let mut next = (**rt.profile()).clone();
    next.system = vec!["new rules".into()];
    next.effort = Some(Effort::High);
    let rt = Runtime::new(next);
    s.reload_profile(rt.profile().clone()).await.unwrap();
    s.set_tool_enabled(tool.clone(), true).await.unwrap();
    s.prompt("second").await.unwrap();
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    s.set_tool_enabled(tool, true).await.unwrap();
    s.prompt("third").await.unwrap();
    s.set_effort(Some(Effort::Low)).await.unwrap();
    s.prompt("fourth").await.unwrap();
    s.set_effort(None).await.unwrap();
    s.prompt("default").await.unwrap();
    s.close().await.unwrap();

    let bodies: Vec<_> =
        p.1.requests()
            .iter()
            .map(|r| encode_request(r).unwrap())
            .collect();
    assert_eq!(bodies.len(), 5);
    for body in &bodies[..4] {
        assert_eq!(body["system"][0]["text"], "initial");
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["tools"], bodies[0]["tools"]);
    }
    let messages = |i: usize| bodies[i]["messages"].as_array().unwrap().as_slice();
    assert!(messages(1).starts_with(messages(0)));
    let section = messages(1);
    assert_eq!(section[2]["role"], "user");
    assert_eq!(section[3]["role"], "system");
    assert_eq!(section[3]["content"][0]["type"], "tool_addition");
    assert!(
        section[3]["content"][1]["text"]
            .as_str()
            .unwrap()
            .ends_with("new rules")
    );
    assert_eq!(
        section[4],
        json!({"role":"system","content":[],"output_config":{"effort":"high"}})
    );
    assert_eq!(&messages(2)[3..5], &section[3..5]);
    assert_eq!(messages(2)[5]["role"], "assistant");
    assert_eq!(messages(2).len(), 7);
    assert_eq!(
        messages(3).last().unwrap()["output_config"]["effort"],
        "low"
    );
    assert_eq!(bodies[4]["system"][0]["text"], "new rules");
    assert!(bodies[4].get("output_config").is_none());
    assert!(messages(4).iter().all(|m| m.get("output_config").is_none()));
}

#[tokio::test]
async fn inline_tool_changes_replay_at_the_original_answer_boundaries() {
    let p = Arc::new(Masked(
        WireFormat::Anthropic,
        ScriptedProvider::new(["one", "two", "three", "four", "five"].map(|text| {
            ion_wire::Response {
                usage: None,
                ..say(text)
            }
        })),
    ));
    let tool = unit("optional");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inline.db");
    let rt = Runtime::builder(p.clone(), super::model())
        .tools(vec![unit("regular")])
        .reserve_tool(tool.spec())
        .compaction(CompactionPolicy {
            context_window: Some(100_000),
            summarizer: Some((
                Arc::new(ScriptedProvider::new([super::say("summary")])),
                super::model(),
            )),
            ..CompactionPolicy::default()
        })
        .build()
        .unwrap();
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("off").await.unwrap();
    s.set_tool_enabled(tool.clone(), true).await.unwrap();
    s.prompt("on").await.unwrap();
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    s.set_tool_enabled(tool.clone(), true).await.unwrap();
    s.prompt("unchanged").await.unwrap();
    s.set_tool_enabled(tool.clone(), false).await.unwrap();
    s.prompt("off again").await.unwrap();
    // With no provider usage, settings should size the same envelope as dispatch.
    let mut projected = p.1.requests().pop().unwrap();
    projected.messages.push(ion_wire::Message {
        role: ion_wire::Role::Assistant,
        parts: say("four").parts,
    });
    let bytes = serde_json::to_vec(&projected).unwrap().len() as u64;
    assert_eq!(
        s.settings().await.unwrap().context_tokens,
        Some((bytes * 2).div_ceil(7))
    );
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    s.prompt("after cut").await.unwrap();
    s.close().await.unwrap();
    let reqs = p.1.requests();
    let bodies: Vec<_> = reqs
        .iter()
        .map(|r| ion_wire::codec::anthropic::encode_request(r).unwrap())
        .collect();
    assert_eq!(bodies.len(), 5);
    assert_eq!(bodies[0]["tools"][0]["defer_loading"], true);
    for (i, body) in bodies.iter().enumerate() {
        assert_eq!(body["tools"], bodies[0]["tools"]);
        let msgs = body["messages"].as_array().unwrap();
        let changes: Vec<_> = msgs
            .iter()
            .enumerate()
            .filter(|(_, m)| m["role"] == "system")
            .map(|(j, m)| {
                assert_eq!(msgs[j - 1]["role"], "user");
                assert_eq!(
                    m["content"][0]["tool"],
                    json!({"type":"tool_reference","name":"optional"})
                );
                (j, m["content"][0]["type"].as_str().unwrap())
            })
            .collect();
        match i {
            1 | 2 => assert_eq!(changes, [(3, "tool_addition")]),
            3 => assert_eq!(changes, [(3, "tool_addition"), (8, "tool_removal")]),
            _ => assert!(changes.is_empty()),
        }
    }
}
