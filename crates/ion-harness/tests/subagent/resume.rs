use super::*;

#[tokio::test]
async fn resume_does_not_silently_change_model_workspace_or_expand_tools() {
    let dir = tempdir().unwrap();
    std::fs::create_dir(dir.path().join("nested")).unwrap();
    let db = dir.path().join("parent.db");
    let alternate = Arc::new(ScriptedProvider::new([
        say("saved"),
        say("inherited"),
        say("continued"),
        say("explicit"),
    ]));
    let mut switched = ion_agent::ResolvedModel::new(alternate.clone(), model("script", "test"));
    switched.effort = Some(ion_ai::Effort::Low);
    let tool = Arc::new(SubagentTool::with_routes(Arc::new(TestRoutes(vec![
        ion_agent::ResolvedModel::new(alternate.clone(), model("other", "child")),
        switched,
    ]))));
    let run = |args| {
        let tool = tool.clone();
        let db = &db;
        let root = dir.path();
        async move {
            let p = Arc::new(ScriptedProvider::new([delegate(args), say("parent done")]));
            let s = rt(p.clone())
                .cwd(root)
                .effort(ion_ai::Effort::High)
                .tools(vec![tool, Arc::new(WriteTool::default())])
                .build()
                .unwrap()
                .open_or_create(db)
                .await
                .unwrap();
            s.prompt("delegate").await.unwrap();
            let result = results(&s).await.pop().unwrap();
            s.close().await.unwrap();
            assert_eq!(p.requests().len(), 2);
            result
        }
    };
    let (_, first) =
        run(json!({"prompt":"start", "model":"other/child", "cwd":"nested", "tools":[]})).await;
    let first: Value = serde_json::from_str(&first).unwrap();
    let id = &first["resume"];
    let nested = dir.path().join("nested");
    std::fs::remove_dir(&nested).unwrap();
    std::fs::write(&nested, "not a directory").unwrap();
    let (status, msg) = run(json!({"prompt":"bad cwd", "resume":id})).await;
    assert_eq!(status, ToolStatus::Error);
    assert!(msg.contains("directory"), "{msg}");
    std::fs::remove_file(&nested).unwrap();
    #[cfg(unix)]
    {
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, &nested).unwrap();
        let (status, msg) =
            run(json!({"prompt":"redirected", "resume":id, "tools":["write"]})).await;
        assert_eq!(status, ToolStatus::Error, "{msg}");
        assert!(msg.contains("workspace"), "{msg}");
        assert_eq!(alternate.requests().len(), 1);
        std::fs::remove_file(&nested).unwrap();
    }
    std::fs::create_dir(&nested).unwrap();
    let (status, msg) = run(json!({"prompt":"inherited", "resume":id})).await;
    assert_eq!(status, ToolStatus::Ok, "{msg}");
    let (status, _) =
        run(json!({"prompt":"continue", "resume":id, "model":"script/test", "tools":[]})).await;
    assert_eq!(status, ToolStatus::Ok);
    let (status, _) = run(json!({
        "prompt":"explicit", "resume":id, "tools":["write"], "thinking":"medium"
    }))
    .await;
    assert_eq!(status, ToolStatus::Ok);
    let requests = alternate.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[1].model, model("other", "child"));
    assert_eq!(requests[2].effort, Some(ion_ai::Effort::Low));
    assert_eq!(requests[3].effort, Some(ion_ai::Effort::Medium));
    assert!(requests[..3].iter().all(|req| req.tools.is_empty()));
    assert_eq!(requests[3].tools.len(), 1);
    assert_eq!(requests[3].tools[0].name, "write");
    assert_eq!(
        text_parts(&requests[2], Role::User),
        ["start", "inherited", "continue"]
    );
}

#[tokio::test]
async fn failed_child_resumes_with_the_observed_result_not_the_effect() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("parent.db");
    let done = |response| vec![Ok(ion_agent::StreamEvent::Done(response))];
    let first = Arc::new(ScriptedProvider::from_events([
        done(delegate(
            json!({"prompt":"record the marker", "tools":["read", "write"]}),
        )),
        done(calls(vec![
            ContentPart::Text("Writing marker".into()),
            call("w", "write", json!({"path":"marker", "content":"once"})),
        ])),
        done(calls(vec![call("r", "read", json!({"path":"marker"}))])),
        vec![Err(ion_agent::WireError::Protocol(
            "malformed reply".into(),
        ))],
        done(say("parent paused")),
    ]));
    let child_tools = || {
        let mut t = tools();
        t.push(Arc::new(SubagentTool::new()));
        t
    };
    let s = rt(first.clone())
        .cwd(dir.path())
        .tools(child_tools())
        .build()
        .unwrap()
        .open_or_create(&db)
        .await
        .unwrap();
    s.prompt("delegate").await.unwrap();
    let [(status, result)] = results(&s).await.try_into().unwrap();
    assert_eq!(status, ToolStatus::Error);
    let report: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(report["outcome"], "incomplete");
    assert_eq!(report["text"], "Writing marker");
    assert_eq!(report["error"], "protocol error: malformed reply");
    let id = report["resume"].as_str().unwrap();
    assert_eq!(first.requests().len(), 5);
    s.close().await.unwrap();
    let marker = dir.path().join("marker");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "once");
    std::fs::write(&marker, "changed").unwrap();

    let next = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"report what you read", "resume":id})),
        say("read once"),
        say("verified"),
    ]));
    let s = rt(next.clone())
        .cwd(dir.path())
        .tools(child_tools())
        .build()
        .unwrap()
        .open_existing(&db)
        .await
        .unwrap();
    s.prompt("continue").await.unwrap();
    let reqs = next.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        reqs[1].tools.iter().map(|t| &*t.name).collect::<Vec<_>>(),
        ["read"]
    );
    assert!(text_parts(&reqs[1], Role::Tool).join("\n").contains("once"));
    assert_eq!(
        text_parts(&reqs[1], Role::User),
        ["record the marker", "report what you read"]
    );
    let report: Value = serde_json::from_str(&results(&s).await[1].1).unwrap();
    assert_eq!(report["outcome"], "completed");
    assert_eq!(report["text"], "read once");
    assert_eq!(report["resume"], id);
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "changed");
    s.close().await.unwrap();
}

#[tokio::test]
async fn resume_reopens_journal_and_seals_full_truncated_output() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("parent.db");
    let answer = "\"🦀\n".repeat(3000);
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"remember the first task", "tools":[]})),
        say(&answer),
        say("parent finished"),
    ]));
    let s = rt(p)
        .tools(vec![Arc::new(SubagentTool::new())])
        .build()
        .unwrap()
        .open_or_create(&db)
        .await
        .unwrap();
    let hist = s.history().unwrap();
    let first = s.prompt("first").await.unwrap();
    let rows = results(&s).await;
    let view: Value = serde_json::from_str(&rows[0].1).unwrap();
    let id = view["resume"].as_str().unwrap();
    let journal = std::path::PathBuf::from(view["journal"].as_str().unwrap());
    assert_eq!(
        journal.parent(),
        Some(
            dir.path()
                .canonicalize()
                .unwrap()
                .join(ion_agent::ChildSession::CHILDREN_DIR)
                .as_path()
        )
    );
    assert_eq!(
        journal.file_name().unwrap().to_str().unwrap(),
        format!("{id}.db")
    );
    assert!(journal.is_file());
    let preview = view["text"].as_str().unwrap();
    assert!(preview.len() < answer.len() && answer.starts_with(preview));
    let artifact = hist
        .page(Seq(0), 64)
        .unwrap()
        .into_iter()
        .find_map(|rec| match rec.entry {
            Entry::ToolResult { artifact, .. } => artifact,
            _ => None,
        })
        .unwrap();
    assert!(artifact.complete);
    assert_eq!(
        hist.artifact_slice(&artifact.id, 0, answer.len()).unwrap(),
        answer.as_bytes()
    );
    s.close().await.unwrap();

    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"read another parent's work", "resume":id})),
        say("denied"),
    ]));
    let other = rt(p.clone())
        .tools(vec![Arc::new(SubagentTool::new())])
        .build()
        .unwrap()
        .open_or_create(dir.path().join("other.db"))
        .await
        .unwrap();
    other.prompt("try parent A's child").await.unwrap();
    assert_eq!(results(&other).await[0].0, ToolStatus::Error);
    assert_eq!(p.requests().len(), 2);
    other.close().await.unwrap();

    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("a", "subagent", json!({"prompt":"continue", "resume":id})),
            call(
                "b",
                "subagent",
                json!({"prompt":"invalid", "resume":"../parent"}),
            ),
            call(
                "c",
                "subagent",
                json!({"prompt":"missing", "resume":"00000000-0000-0000-0000-000000000000"}),
            ),
        ]),
        say("continued"),
        say("parent finished"),
    ]));
    let s = rt(p.clone())
        .tools(vec![Arc::new(SubagentTool::new())])
        .build()
        .unwrap()
        .open_existing(&db)
        .await
        .unwrap();
    s.prompt("follow up").await.unwrap();
    let reqs = p.requests();
    assert_eq!(
        text_parts(&reqs[1], Role::User),
        ["remember the first task", "continue"]
    );
    assert_eq!(text_parts(&reqs[1], Role::Assistant), [answer.as_str()]);
    let rows = results(&s).await;
    let next: Value = serde_json::from_str(&rows[1].1).unwrap();
    assert_eq!(next["resume"], id);
    assert_eq!(next["journal"], view["journal"]);
    assert_eq!(next["turn"], 2);
    assert_eq!(next["text"], "continued");
    assert_eq!(rows[2].0, ToolStatus::Error);
    assert!(rows[2].1.contains("invalid child resume ID"));
    assert_eq!(rows[3].0, ToolStatus::Error);
    assert!(!std::fs::read_dir(dir.path()).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with("-00000000-0000-0000-0000-000000000000.db")
    }));
    assert_eq!(s.wait(first.turn).await.unwrap(), first);
    s.close().await.unwrap();
}

#[tokio::test]
async fn resuming_read_only_child_without_tools_preserves_narrowed_selection() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("parent.db");
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![call(
            "a",
            "subagent",
            json!({"prompt": "first", "tools": ["read"]}),
        )]),
        say("first child done"),
        say("parent turn 1"),
    ]));
    let tools = || {
        let mut t = ion_harness::tools();
        t.push(Arc::new(SubagentTool::new()));
        t
    };
    let s = rt(p.clone())
        .cwd(dir.path())
        .tools(tools())
        .build()
        .unwrap()
        .open_or_create(&db)
        .await
        .unwrap();
    s.prompt("start").await.unwrap();
    let view: Value = serde_json::from_str(&results(&s).await[0].1).unwrap();
    let id = view["resume"].as_str().unwrap().to_owned();
    let reqs = p.requests();
    let first_tools: Vec<_> = reqs[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(first_tools, ["read"]);
    s.close().await.unwrap();

    // Resuming with no explicit tools must intersect the
    // previous narrowed tool set rather than expanding to all read-only tools.
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![call(
            "b",
            "subagent",
            json!({"prompt": "continue", "resume": id}),
        )]),
        say("second child done"),
        say("parent turn 2"),
    ]));
    let s = rt(p.clone())
        .cwd(dir.path())
        .tools(tools())
        .build()
        .unwrap()
        .open_existing(&db)
        .await
        .unwrap();
    s.prompt("resume").await.unwrap();
    let reqs = p.requests();
    let resumed_tools: Vec<_> = reqs[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(resumed_tools, ["read"]);
    s.close().await.unwrap();
}

#[tokio::test]
async fn uncertain_child_report_identifies_the_journal_without_inviting_a_retry() {
    use ion_agent::{ChildSession, RuntimeError};
    use ion_session::SqliteHistory;

    let dir = tempdir().unwrap();
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt": "check", "tools": ["worker"]})),
        calls(vec![call("b", "worker", json!({}))]),
        say("child done"),
        say("parent done"),
    ]));
    let worker = probe("worker", |_, _| async {
        Err(ToolError::Cleanup("worker failed to join".into()))
    });
    let db = dir.path().join("parent.db");
    let s = rt(p.clone())
        .cwd(dir.path())
        .tools(vec![Arc::new(SubagentTool::new()), worker])
        .build()
        .unwrap()
        .open_or_create(&db)
        .await
        .unwrap();
    let err = s.prompt("delegate").await.unwrap_err();
    assert!(matches!(err, RuntimeError::Tool(ToolError::Cleanup(_))));
    let [(status, body)] = results(&s).await.try_into().unwrap();
    assert_eq!(status, ToolStatus::Unknown);
    let report: Value = serde_json::from_str(&body).unwrap_or_else(|_| panic!("{body}"));
    assert_eq!(report["outcome"], "unknown");
    assert!(report.get("resume").is_none());
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("worker failed to join")
    );
    let id = report["child_id"].as_str().unwrap();
    let requests = p.requests();
    let [seen] = text_parts(requests.last().unwrap(), Role::Tool)
        .try_into()
        .unwrap();
    assert!(seen.contains("verify before retrying"));
    assert!(seen.ends_with(&body));
    let child = SqliteHistory::open(
        dir.path()
            .join(ChildSession::CHILDREN_DIR)
            .join(format!("{id}.db")),
    )
    .unwrap();
    let saved = child.reopen_state().unwrap();
    assert_eq!(saved.head.session.0, id);
    assert_eq!(&saved.delegation.unwrap().parent, s.id());
    let close = s.close().await.unwrap();
    assert_eq!(close.cleanup_errors.len(), 1);
    assert!(close.cleanup_errors[0].contains(id));
    assert!(close.cleanup_errors[0].contains("worker failed to join"));
    let parent = SqliteHistory::open(db).unwrap();
    let rows = parent.page(Seq(0), 64).unwrap();
    assert!(rows.iter().any(|row| matches!(
        &row.entry,
        Entry::ToolResult { model_view, status: ToolStatus::Unknown, .. } if model_view == &body
    )));
}

#[tokio::test]
async fn completed_child_discloses_yielded_commands_interrupted_on_close() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("parent.db");
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt": "start background check", "tools": ["bash"]})),
        calls(vec![call(
            "b",
            "bash",
            json!({"command": "sleep 30", "yield_ms": 50}),
        )]),
        say("started background server"),
        say("parent done"),
    ]));
    let mut all = tools();
    all.push(Arc::new(SubagentTool::new()));
    let s = rt(p)
        .cwd(dir.path())
        .tools(all)
        .build()
        .unwrap()
        .open_or_create(&db)
        .await
        .unwrap();
    s.prompt("delegate").await.unwrap();
    let [(status, body)] = results(&s).await.try_into().unwrap();
    assert_eq!(status, ToolStatus::Ok);
    let report: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(report["outcome"], "completed");
    assert_eq!(report["text"], "started background server");
    assert_eq!(report["commands"]["interrupted_on_close"], 1);
    assert!(report["resume"].is_string());
    s.close().await.unwrap();
}
