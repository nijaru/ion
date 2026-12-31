use super::*;

fn schema() -> Value {
    json!({"type":"object","properties":{"count":{"type":"integer"}},"required":["count"],"additionalProperties":false})
}

#[tokio::test]
async fn invalid_schemas_fail_before_creating_any_child_journal() {
    let dir = tempdir().unwrap();
    let invalid = [
        json!(false),
        json!({}),
        json!({"type":"array"}),
        json!({"type":"object","properties":{"x":{"type":"not-a-type"}}}),
        json!({"type":"object","description":"a".repeat(16 * 1024)}),
    ];
    let count = invalid.len();
    let bad = invalid
        .into_iter()
        .enumerate()
        .map(|(i, schema)| {
            call(
                &format!("bad{i}"),
                "subagent",
                json!({"prompt":"fail", "tools":[], "schema":schema}),
            )
        })
        .collect();
    let p = Arc::new(ScriptedProvider::new([calls(bad), say("done")]));
    let s = rt(p.clone())
        .tools(vec![Arc::new(SubagentTool::new())])
        .build()
        .unwrap()
        .open_new(dir.path().join("parent.db"))
        .await
        .unwrap();
    s.prompt("delegate").await.unwrap();
    let rows = results(&s).await;
    assert_eq!(rows.len(), count);
    for (status, msg) in rows {
        assert_eq!(status, ToolStatus::Error, "{msg}");
        assert!(msg.contains("schema"), "{msg}");
    }
    assert_eq!(p.requests().len(), 2);
    assert!(
        !dir.path()
            .join(ion_agent::ChildSession::CHILDREN_DIR)
            .exists()
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn reply_only_child_corrects_invalid_arguments_then_finishes_without_prose() {
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"count", "schema":schema(), "tools":[]})),
        calls(vec![call("bad", "reply", json!({"count":"two"}))]),
        calls(vec![call("good", "reply", json!({"count":2}))]),
        say("parent done"),
    ]));
    let s = rt(p.clone())
        .tools(vec![Arc::new(SubagentTool::new())])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let end = s.prompt("delegate").await.unwrap();
    assert_eq!(end.text, "parent done");
    let requests = p.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[1].tools.len(), 1);
    assert_eq!(requests[1].tools[0].name, "reply");
    assert_eq!(requests[1].tools[0].schema, schema());
    assert!(
        requests[2]
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|part| matches!(part,
        ContentPart::ToolResult { call_id, is_error:true, .. } if call_id == "bad"))
    );
    assert!(requests[3].tools.iter().all(|t| t.name != "reply"));
    let view: Value = serde_json::from_str(&results(&s).await[0].1).unwrap();
    assert_eq!(view, json!({"outcome":"completed", "reply":{"count":2}}));
    s.close().await.unwrap();
}

#[tokio::test]
async fn missing_reply_is_an_error_with_a_usable_resume_id() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("parent.db");
    let run = |args, response| {
        let db = db.clone();
        async move {
            let p = Arc::new(ScriptedProvider::new([
                delegate(args),
                response,
                say("done"),
            ]));
            let s = rt(p)
                .tools(vec![Arc::new(SubagentTool::new())])
                .build()
                .unwrap()
                .open_or_create(db)
                .await
                .unwrap();
            s.prompt("delegate").await.unwrap();
            let (status, text) = results(&s).await.pop().unwrap();
            s.close().await.unwrap();
            (status, serde_json::from_str::<Value>(&text).unwrap())
        }
    };
    let (status, missing) = run(json!({"prompt":"count", "schema":schema()}), say("two")).await;
    assert_eq!(status, ToolStatus::Error);
    assert!(missing["error"].as_str().unwrap().contains("reply"));
    let id = missing["resume"].as_str().unwrap();
    let (status, view) = run(
        json!({"prompt":"use reply", "schema":schema(), "resume":id}),
        calls(vec![call("good", "reply", json!({"count":2}))]),
    )
    .await;
    assert_eq!(status, ToolStatus::Ok);
    assert_eq!(view["reply"], json!({"count":2}));
    assert_eq!(view["resume"], id);
}

#[tokio::test]
async fn structured_recovery_distinguishes_old_evidence_from_a_new_answer() {
    use ion_session::{CommitPlan, Journal, SessionId, SqliteJournal};
    for lost_sibling in [false, true] {
        let dir = tempdir().unwrap();
        let db = dir.path().join("parent.db");
        let children = dir.path().join(ion_agent::ChildSession::CHILDREN_DIR);
        let runtime = |p| {
            rt(p)
                .cwd(dir.path())
                .tools(vec![
                    Arc::new(SubagentTool::new()),
                    Arc::new(WriteTool::default()),
                ])
                .build()
                .unwrap()
        };
        let mut batch = vec![call("answer", "reply", json!({"count":1}))];
        if lost_sibling {
            batch.push(call(
                "write",
                "write",
                json!({"path":"marker", "content":"done"}),
            ));
        }
        let p = Arc::new(ScriptedProvider::new([
            delegate(json!({"prompt":"first", "schema":schema(), "tools":["write"]})),
            calls(batch),
            say("done"),
        ]));
        let s = runtime(p).open_new(&db).await.unwrap();
        s.prompt("delegate").await.unwrap();
        let original: Value = serde_json::from_str(&results(&s).await[0].1).unwrap();
        s.close().await.unwrap();

        // Copy an authentic delegated prefix at the crash cut. Either only the
        // idempotent reply is outstanding, or it committed before the unsafe write.
        let path = children.join(format!("{}.db", original["resume"].as_str().unwrap()));
        let source = SqliteJournal::open_existing(&path).unwrap();
        let records = source.all_records().unwrap();
        let cut = records
            .iter()
            .position(|r| r.entry.kind() == "final_reply")
            .unwrap()
            + usize::from(lost_sibling);
        let id = uuid::Uuid::now_v7().to_string();
        let mut child = SqliteJournal::open_new_delegated(
            children.join(format!("{id}.db")),
            SessionId(id.clone()),
            None,
            source.reopen_state().unwrap().delegation.unwrap(),
        )
        .unwrap();
        child
            .commit(CommitPlan::new(
                &child.head().unwrap(),
                records[..cut].iter().map(|r| r.entry.clone()).collect(),
            ))
            .unwrap();
        drop(child);
        drop(source);

        // The old write grant is not a capability. A narrower follow-up
        // must leave the interrupted turn untouched, even with a valid reply.
        let denied = Arc::new(ScriptedProvider::new([
            delegate(json!({"prompt":"no writes", "resume":id, "schema":schema(), "tools":[]})),
            say("refused"),
        ]));
        let s = runtime(denied.clone()).open_existing(&db).await.unwrap();
        s.prompt("resume without write").await.unwrap();
        assert_eq!(results(&s).await.last().unwrap().0, ToolStatus::Error);
        assert_eq!(denied.requests().len(), 2);
        s.close().await.unwrap();
        let unchanged = SqliteJournal::open_existing(children.join(format!("{id}.db"))).unwrap();
        assert_eq!(unchanged.all_records().unwrap().len(), cut);
        drop(unchanged);

        let mut responses = vec![delegate(
            json!({"prompt":"second", "resume":id, "schema":schema(), "tools":["write"]}),
        )];
        if !lost_sibling {
            responses.push(calls(vec![call("new", "reply", json!({"count":2}))]));
        }
        responses.push(say("done"));
        let p = Arc::new(ScriptedProvider::new(responses));
        let s = runtime(p.clone()).open_existing(&db).await.unwrap();
        s.prompt("resume").await.unwrap();
        let (status, body) = results(&s).await.pop().unwrap();
        let view: Value = serde_json::from_str(&body).unwrap_or_else(|_| panic!("{body}"));
        let requests = p.requests();
        if lost_sibling {
            assert_eq!(requests.len(), 2);
            assert_eq!(status, ToolStatus::Error);
            assert_eq!(view["outcome"], "incomplete");
            assert_eq!(view["reply"]["count"], 1);
            let error = view["error"].as_str().unwrap();
            let occ = records
                .iter()
                .find_map(|r| match &r.entry {
                    Entry::ToolIntent { tool, occ, .. } if tool == "write" => Some(occ),
                    _ => None,
                })
                .unwrap();
            assert!(error.contains(&format!("{}:{}", occ.seq.0, occ.idx)));
            assert!(error.contains("follow-up not submitted"));
        } else {
            assert_eq!(requests.len(), 3);
            assert_eq!(text_parts(&requests[1], Role::User).last(), Some(&"second"));
            assert_eq!(status, ToolStatus::Ok);
            assert_eq!(view["reply"]["count"], 2);
        }
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn terminal_reply_still_joins_the_rest_of_the_tool_batch() {
    let dir = tempdir().unwrap();
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"write", "schema":schema(), "tools":["write"]})),
        calls(vec![
            call("answer", "reply", json!({"count":1})),
            call("write", "write", json!({"path":"marker", "content":"done"})),
        ]),
        say("parent done"),
    ]));
    let s = rt(p.clone())
        .cwd(dir.path())
        .tools(vec![
            Arc::new(SubagentTool::new()),
            Arc::new(WriteTool::default()),
        ])
        .build()
        .unwrap()
        .open_new(dir.path().join("parent.db"))
        .await
        .unwrap();
    assert_eq!(s.prompt("delegate").await.unwrap().text, "parent done");
    assert_eq!(p.requests().len(), 3);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("marker")).unwrap(),
        "done"
    );
    let view: Value = serde_json::from_str(&results(&s).await[0].1).unwrap();
    assert_eq!(view["reply"], json!({"count":1}));
    let path = dir
        .path()
        .join(ion_agent::ChildSession::CHILDREN_DIR)
        .join(format!("{}.db", view["resume"].as_str().unwrap()));
    let child = ion_session::sqlite::SqliteHistory::open(&path).unwrap();
    let records = child.page(Seq(0), 64).unwrap();
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::ToolIntent { tool, replay:ion_session::ReplayPolicy::Idempotent, .. } if tool == "reply")));
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::TurnEnded {
            outcome: TurnOutcome::Completed,
            ..
        }
    ));
    s.close().await.unwrap();
}
