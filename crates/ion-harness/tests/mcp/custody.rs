use super::*;

#[tokio::test]
async fn stdio_mismatched_id_invalidates_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = stdio(dir.path(), &[]);
    let (rt, _) = runtime(
        vec![mcp.search_tool()],
        vec![
            batch(vec![echo("wrong", "wrong-id")]),
            batch(vec![echo("next", "next")]),
        ],
    );
    let s = rt.open_memory().await.unwrap();
    s.prompt("test IDs").await.unwrap();
    let page = s.page(Seq(0), 128).await.unwrap();
    assert!(page.iter().any(|r| matches!(&r.entry, Entry::ToolResult {
        tool, model_view, status: ToolStatus::Unknown, ..
    } if tool == ECHO && model_view.contains("unexpected MCP response ID"))));
    assert!(page.iter().any(|r| matches!(&r.entry, Entry::ToolResult {
        tool, model_view, status: ToolStatus::Ok, ..
    } if tool == ECHO && model_view.contains("next"))));
    let [first, second] = pids(dir.path()).try_into().unwrap();
    reaped(first);
    s.close().await.unwrap();
    mcp.close().await.unwrap();
    reaped(second);
}

#[tokio::test]
async fn malformed_call_results_are_not_success_or_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = stdio(dir.path(), &[]);
    let calls = [
        "bad-flag",
        "bad-content",
        "pending",
        "empty",
        "bad-structured",
        "null-structured",
        "bad-text",
        "receipt",
    ];
    let attempts = calls.iter().map(|id| batch(vec![echo(id, id)])).collect();
    let (rt, _) = runtime(vec![mcp.search_tool()], attempts);
    let session = rt.open_or_create(dir.path().join("ion.db")).await.unwrap();
    session.prompt("check replies").await.unwrap();
    let page = session.page(Seq(0), 128).await.unwrap();
    let mut results = page.iter().filter_map(|r| match &r.entry {
        Entry::ToolResult {
            tool,
            status,
            model_view,
            artifact,
            ..
        } if tool == ECHO => Some((status, model_view, artifact)),
        _ => None,
    });
    for id in &calls[..calls.len() - 1] {
        let (status, view, _) = results.next().unwrap();
        assert_eq!(*status, ToolStatus::Unknown, "{id}: {view}");
        assert!(view.contains("invalid MCP tools/call result"), "{view}");
    }
    let (status, view, artifact) = results.next().unwrap();
    assert_eq!(*status, ToolStatus::Ok);
    assert_eq!(view, r#"{"value":42}"#);
    let raw = session
        .history()
        .unwrap()
        .artifact_slice(&artifact.as_ref().unwrap().id, 0, 1024)
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).unwrap()["x-receipt"],
        "kept"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        calls.join("\n") + "\n"
    );
    session.close().await.unwrap();
    mcp.close().await.unwrap();
}

#[tokio::test]
async fn stdio_cancel_notifies_the_server_and_records_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = stdio(dir.path(), &[]);
    let (rt, _) = runtime(
        vec![mcp.search_tool()],
        vec![batch(vec![echo("cancel", "cancel")])],
    );
    let s = rt.open_memory().await.unwrap();
    let turn = s
        .submit(ion_agent::Message {
            role: ion_agent::Role::User,
            parts: vec![ContentPart::Text("cancel".into())],
        })
        .await
        .unwrap()
        .turn();
    timeout(Duration::from_secs(5), async {
        while fs::read_to_string(dir.path().join("calls")).as_deref().ok() != Some("cancel\n") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    s.interrupt().await.unwrap();
    s.wait(turn).await.unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("cancelled")).unwrap(),
        "3"
    );
    assert!(
        s.page(Seq(0), 128)
            .await
            .unwrap()
            .iter()
            .any(|r| matches!(&r.entry,
        Entry::ToolResult { tool, status: ToolStatus::Unknown, .. } if tool == ECHO))
    );
    let [pid] = pids(dir.path()).try_into().unwrap();
    reaped(pid);
    s.close().await.unwrap();
    mcp.close().await.unwrap();
}

#[tokio::test]
async fn stdio_redacts_discovery_and_successful_artifacts_and_refreshes_the_spec() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = stdio(dir.path(), &[]);
    let refresh = call("refresh", "mcp_search", json!({"refresh":true}));
    let (rt, script) = runtime(
        vec![mcp.search_tool()],
        vec![batch(vec![refresh]), batch(vec![echo("secret", "secret")])],
    );
    let db = dir.path().join("ion.db");
    let s = rt.open_or_create(&db).await.unwrap();
    s.prompt("redaction").await.unwrap();
    for (i, rev) in [(1, "1"), (2, "2")] {
        let reqs = script.requests();
        let spec = reqs[i].tools.iter().find(|t| t.name == ECHO).unwrap();
        assert_eq!(spec.description, format!("Repeat text {rev}: [REDACTED]"));
        assert_eq!(spec.schema["description"], "[REDACTED]");
    }
    let page = s.page(Seq(0), 128).await.unwrap();
    let history = SqliteHistory::open(&db).unwrap();
    let mut rows = 0;
    for r in page {
        let Entry::ToolResult {
            tool,
            model_view,
            artifact,
            status: ToolStatus::Ok,
            ..
        } = r.entry
        else {
            continue;
        };
        match tool.as_str() {
            "mcp_search" => {
                let result = serde_json::from_str::<Value>(&model_view).unwrap();
                assert_eq!(
                    result["tools"],
                    if rows == 0 { json!([ECHO]) } else { json!([]) }
                );
            }
            ECHO => {
                let raw = history
                    .artifact_slice(&artifact.unwrap().id, 0, 1024)
                    .unwrap();
                let raw: Value = serde_json::from_slice(&raw).unwrap();
                assert_eq!(raw["structuredContent"]["text"], "[REDACTED]");
                assert_eq!(raw["content"][0]["text"], r#""[REDACTED]""#);
                assert!(model_view.contains("[REDACTED]"));
            }
            _ => continue,
        }
        assert!(!model_view.contains(SECRET));
        rows += 1;
    }
    assert_eq!(rows, 3);
    s.close().await.unwrap();
    mcp.close().await.unwrap();
}

#[cfg(feature = "code-mode")]
#[tokio::test]
async fn unobserved_mcp_call_propagates_through_codemode() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = stdio(dir.path(), &[]);
    let code = call(
        "script",
        "codemode",
        json!({
            "code":format!("try:\n    call_tool('{ECHO}', {{'text':'crash'}})\nexcept Exception:\n    pass")
        }),
    );
    let tools = vec![
        mcp.search_tool(),
        Arc::new(ion_harness::code_mode::CodeExecTool::new(
            ion_harness::code_mode::CodeLimits::default().allow_untracked_memory(),
        )),
    ];
    let (rt, _) = runtime(tools, vec![batch(vec![code])]);
    let s = rt.open_memory().await.unwrap();
    s.prompt("crash").await.unwrap();
    let page = s.page(Seq(0), 128).await.unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "crash\n"
    );
    let child = page
        .iter()
        .find_map(|r| match &r.entry {
            Entry::ChildToolObserved {
                status, model_view, ..
            } => Some((status, model_view)),
            _ => None,
        })
        .unwrap();
    let parent = page
        .iter()
        .find_map(|r| match &r.entry {
            Entry::ToolResult {
                tool,
                status,
                model_view,
                ..
            } if tool == "codemode" => Some((status, model_view)),
            _ => None,
        })
        .unwrap();
    for (status, text) in [child, parent] {
        assert_eq!(
            *status,
            ToolStatus::Unknown,
            "child: {child:?}, parent: {parent:?}"
        );
        assert!(
            text.contains("outcome was not observed"),
            "child: {child:?}, parent: {parent:?}"
        );
    }
    let [pid] = pids(dir.path()).try_into().unwrap();
    reaped(pid);
    let report = s.close().await.unwrap();
    assert!(
        report.cleanup_errors.is_empty(),
        "{:?}",
        report.cleanup_errors
    );
    mcp.close().await.unwrap();
}

#[tokio::test]
async fn child_activation_reports_only_tools_accepted_by_its_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = stdio(dir.path(), &[]);
    let child = Arc::new(ScriptedProvider::new([
        batch(vec![search()]),
        Response {
            stop: StopReason::EndTurn,
            ..batch(vec![ContentPart::Text("child done".into())])
        },
    ]));
    let delegate: Arc<dyn Tool> = Arc::new(fn_tool(
        ToolSpec {
            name: "delegate".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        {
            let child = child.clone();
            move |_: Value, ctx| {
                let child = child.clone();
                async move {
                    ctx.spawn_child(ion_agent::ChildSession {
                        tools: Some(vec!["mcp_search".into()]),
                        model: Some(ion_agent::ResolvedModel::new(
                            child,
                            ModelRef {
                                provider: ProviderId("script".into()),
                                model: ModelId("test".into()),
                            },
                        )),
                        ..ion_agent::ChildSession::new("try activation")
                    })
                    .await
                    .map_err(|err| ion_agent::ToolError::Failed(err.to_string()))?;
                    Ok(ion_agent::ToolOutput::default())
                }
            }
        },
    ));
    let calls = batch(vec![
        call("child", "delegate", json!({})),
        echo("parent", "still active"),
    ]);
    let (rt, _) = runtime(vec![delegate, mcp.search_tool()], vec![calls]);
    let s = rt.open_memory().await.unwrap();
    s.prompt("test catalog scope").await.unwrap();
    let reqs = child.requests();
    assert_eq!(
        reqs[1]
            .tools
            .iter()
            .map(|spec| spec.name.as_str())
            .collect::<Vec<_>>(),
        ["mcp_search"]
    );
    assert!(
        reqs[1]
            .messages
            .iter()
            .flat_map(|msg| &msg.parts)
            .any(|part| matches!(
                part, ContentPart::ToolResult { text, .. } if serde_json::from_str::<Value>(text).unwrap()["tools"] == json!([])
            ))
    );
    assert!(
        s.page(Seq(0), 128)
            .await
            .unwrap()
            .iter()
            .any(|r| matches!(&r.entry,
        Entry::ToolResult { tool, status: ToolStatus::Ok, .. } if tool == ECHO))
    );
    s.close().await.unwrap();
    mcp.close().await.unwrap();
}

#[tokio::test]
async fn reconnect_rejects_changed_schema_before_sending_call() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = stdio(dir.path(), &[]);
    let (rt, _) = runtime(
        vec![mcp.search_tool()],
        vec![
            batch(vec![echo("change", "change")]),
            batch(vec![echo("next", "next")]),
        ],
    );
    let s = rt.open_memory().await.unwrap();
    s.prompt("reconnect").await.unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "change\n"
    );
    let rows = s.page(Seq(0), 128).await.unwrap();
    assert!(rows.iter().any(|r| matches!(
        &r.entry,
        Entry::ToolResult { tool, status: ToolStatus::Error, model_view, .. }
            if tool == ECHO && model_view.contains("changed after reconnect")
    )));
    s.close().await.unwrap();
    mcp.close().await.unwrap();
}
