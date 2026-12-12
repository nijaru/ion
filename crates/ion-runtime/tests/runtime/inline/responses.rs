use super::super::extensions::spec;
use super::{
    Arc, Masked, Runtime, ScriptedProvider, ToolCatalog, WireFormat, model, say, tempdir, unit,
};
use ion_runtime::{ToolOutput, fn_tool};
use ion_wire::codec::responses::encode_request;

#[tokio::test]
async fn rebase_once_for_masks_and_top_level_replacements() {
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
    let mut spec = spec("first");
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
async fn unanswered_removal_does_not_reset_committed_tool_history() {
    use ion_wire::{StreamEvent, WireError};
    let p = Arc::new(Masked(
        WireFormat::Responses,
        ScriptedProvider::from_events([
            vec![Ok(StreamEvent::Done(say("first")))],
            vec![Ok(StreamEvent::Done(say("added")))],
            vec![Err(WireError::InvalidRequest("rejected".into()))],
            vec![Ok(StreamEvent::Done(say("restored")))],
            vec![Ok(StreamEvent::Done(say("later")))],
        ]),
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
    let path = dir.path().join("pending.db");
    let s = runtime(vec![unit("read")]).open_new(&path).await.unwrap();
    s.prompt("start").await.unwrap();
    s.catalog().extend(vec![unit("lookup")]).unwrap();
    s.prompt("add").await.unwrap();
    s.stage_tools(ToolCatalog::new([unit("read")]).unwrap());
    assert!(matches!(
        s.prompt("remove").await.unwrap().outcome,
        ion_runtime::TurnOutcome::Failed(_)
    ));
    s.close().await.unwrap();
    let s = runtime(vec![unit("read"), unit("lookup")])
        .open_existing(&path)
        .await
        .unwrap();
    s.prompt("restore").await.unwrap();
    s.prompt("later").await.unwrap();
    s.close().await.unwrap();
    let reqs = p.1.requests();
    assert_eq!(reqs[1].tool_history.as_ref().unwrap()[0].added, ["lookup"]);
    assert!(reqs[2].tool_history.as_ref().unwrap().is_empty());
    assert_eq!(reqs[3].tool_history, reqs[1].tool_history);
    assert_eq!(reqs[4].tool_history, reqs[1].tool_history);
}

#[tokio::test]
async fn default_effort_only_resets_effort_after_an_answer() {
    use ion_wire::{Effort, StreamEvent, WireError};
    let p = Arc::new(Masked(
        WireFormat::Responses,
        ScriptedProvider::from_events([
            vec![Ok(StreamEvent::Done(say("first")))],
            vec![Ok(StreamEvent::Done(say("added")))],
            vec![Err(WireError::InvalidRequest("rejected".into()))],
            vec![Ok(StreamEvent::Done(say("restored")))],
            vec![Ok(StreamEvent::Done(say("default")))],
            vec![Ok(StreamEvent::Done(say("later")))],
        ]),
    ));
    let mut target = model();
    target.model.0 = "gpt-6.2-sol".into();
    let rt = Runtime::builder(p.clone(), target)
        .tools(vec![unit("read")])
        .effort(Effort::Low)
        .build()
        .unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("effort.db");
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("start").await.unwrap();
    s.catalog().extend(vec![unit("lookup")]).unwrap();
    s.set_effort(Some(Effort::High)).await.unwrap();
    s.prompt("add").await.unwrap();
    s.set_effort(None).await.unwrap();
    assert!(matches!(
        s.prompt("reset").await.unwrap().outcome,
        ion_runtime::TurnOutcome::Failed(_)
    ));
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    s.catalog().extend(vec![unit("lookup")]).unwrap();
    s.set_effort(Some(Effort::High)).await.unwrap();
    s.prompt("restore").await.unwrap();
    s.set_effort(None).await.unwrap();
    s.prompt("default").await.unwrap();
    s.set_effort(Some(Effort::Low)).await.unwrap();
    s.prompt("later").await.unwrap();
    s.close().await.unwrap();

    let reqs = p.1.requests();
    let bodies: Vec<_> = reqs.iter().map(|r| encode_request(r).unwrap()).collect();
    for body in &bodies[1..] {
        assert_eq!(body["tools"], bodies[0]["tools"]);
        assert_eq!(body["input"][2]["type"], "additional_tools");
    }
    assert_eq!(bodies[3]["reasoning"]["effort"], "low");
    assert_eq!(bodies[3]["input"][3]["reasoning"]["effort"], "high");
    for i in [2, 4, 5] {
        assert!(bodies[i].get("reasoning").is_none());
        let updates: Vec<_> = bodies[i]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "configuration_update")
            .map(|item| item["reasoning"]["effort"].as_str().unwrap())
            .collect();
        if i == 5 {
            assert_eq!(updates, ["low"]);
        } else {
            assert!(updates.is_empty());
        }
    }
}

#[tokio::test]
async fn append_discovery_and_replacement_then_rebase_on_removal() {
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
    let mut spec = spec("lookup");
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
