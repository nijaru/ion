use super::*;

#[tokio::test]
async fn fork_copies_only_settled_history_and_no_authority() {
    for saved in [false, true] {
        let dir = tempdir().unwrap();
        let db = dir.path().join("parent.db");
        let p = Arc::new(ScriptedProvider::new([
            say("The token is apricot."),
            delegate(json!({"prompt":"check the token", "fork":true})),
            calls(vec![
                call("w", "write", json!({"path":"marker", "content":"bad"})),
                call("b", "bash", json!({"command":"touch shell-marker"})),
                call("a", "ask", json!({"text":"token?"})),
                call("s", "subagent", json!({"prompt":"delegate again"})),
            ]),
            say("confirmed"),
            say("parent done"),
        ]));
        let mut ts = tools();
        ts.push(Arc::new(SubagentTool::new()));
        let inbox = ion_agent::DecisionInbox::default();
        ts.push(Arc::new(ion_harness::AskTool(inbox.sender())));
        let runtime = rt(p.clone()).cwd(dir.path()).tools(ts).build().unwrap();
        let s = if saved {
            runtime.open_new(&db).await
        } else {
            runtime.open_memory().await
        }
        .unwrap();
        let first = s.prompt("remember apricot").await.unwrap();
        let prefix = s.page(Seq(0), 64).await.unwrap();
        let end = s.prompt("delegate now").await.unwrap();
        assert_eq!(end.text, "parent done");
        let requests = p.requests();
        assert_eq!(requests.len(), 5);
        let child = &requests[2];
        assert_eq!(
            text_parts(child, Role::User),
            ["remember apricot", "check the token"]
        );
        assert_eq!(
            text_parts(child, Role::Assistant),
            ["The token is apricot."]
        );
        assert!(text_parts(child, Role::Tool).is_empty());
        assert!(child.tools.iter().any(|t| t.name == "read"));
        assert!(child.tools.iter().all(|t| !matches!(
            t.name.as_str(),
            "ask" | "subagent" | "bash" | "edit" | "write"
        )));
        assert_eq!(
            text_parts(&requests[3], Role::Tool)
                .join("\n")
                .matches("unknown tool")
                .count(),
            4
        );
        assert!(!dir.path().join("marker").exists());
        assert!(!dir.path().join("shell-marker").exists());
        assert!(inbox.pending().is_empty());
        let parent = s.page(Seq(0), 128).await.unwrap();
        assert_eq!(parent[..prefix.len()], prefix);
        assert_eq!(
            parent
                .iter()
                .filter(|r| matches!(r.entry, Entry::TurnStarted { .. }))
                .count(),
            2
        );
        let [(status, body)] = results(&s).await.try_into().unwrap();
        assert_eq!(status, ToolStatus::Ok, "{body}");
        let view: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["text"], "confirmed");
        if saved {
            let path = view["journal"].as_str().unwrap();
            let history = ion_session::sqlite::SqliteHistory::open(path).unwrap();
            let origin = history.header().unwrap().delegation.unwrap();
            let cut = history.lineage().unwrap().parent.unwrap();
            assert_eq!(&origin.parent, s.id());
            assert_eq!(cut, s.history().unwrap().fork_cut(first.rev).unwrap());
            assert_eq!(history.page(Seq(0), prefix.len()).unwrap(), prefix);
            assert!(parent.iter().any(|r| matches!(&r.entry, Entry::ToolIntent { occ, tool, .. } if *occ == origin.occurrence && tool == "subagent")));
            let id = view["resume"].as_str().unwrap();
            s.close().await.unwrap();
            let next = Arc::new(ScriptedProvider::new([
                delegate(json!({"prompt":"again", "resume":id})),
                say("still apricot"),
                say("done"),
            ]));
            let s = rt(next.clone())
                .cwd(dir.path())
                .tools(vec![Arc::new(SubagentTool::new())])
                .build()
                .unwrap()
                .open_existing(&db)
                .await
                .unwrap();
            assert_eq!(s.prompt("resume").await.unwrap().text, "done");
            assert_eq!(
                text_parts(&next.requests()[1], Role::User),
                ["remember apricot", "check the token", "again"]
            );
            s.close().await.unwrap();
        } else {
            assert!(view.get("resume").is_none());
            s.close().await.unwrap();
        }
    }
}

#[tokio::test]
async fn fork_rejects_resume_and_parent_only_tools_before_launch() {
    let dir = tempdir().unwrap();
    let inbox = ion_agent::DecisionInbox::default();
    let p = Arc::new(ScriptedProvider::new([
        calls(vec![
            call(
                "a",
                "subagent",
                json!({"prompt":"fork", "fork":true, "resume":"not-an-id"}),
            ),
            call(
                "b",
                "subagent",
                json!({"prompt":"ask", "fork":true, "tools":["ask"]}),
            ),
            call(
                "c",
                "subagent",
                json!({"prompt":"again", "fork":true, "tools":["subagent"]}),
            ),
        ]),
        say("done"),
    ]));
    let s = rt(p.clone())
        .tools(vec![
            Arc::new(SubagentTool::new()),
            Arc::new(ion_harness::AskTool(inbox.sender())),
        ])
        .build()
        .unwrap()
        .open_new(dir.path().join("parent.db"))
        .await
        .unwrap();
    s.prompt("delegate").await.unwrap();
    let rows = results(&s).await;
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.0 == ToolStatus::Error));
    assert!(rows[0].1.contains("mutually exclusive"));
    assert!(rows[1..].iter().all(|r| r.1.contains("parent-only")));
    assert_eq!(p.requests().len(), 2);
    assert!(
        !dir.path()
            .join(ion_agent::ChildSession::CHILDREN_DIR)
            .exists()
    );
    s.close().await.unwrap();
}
