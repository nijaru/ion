use super::*;

#[tokio::test]
async fn resume_reopens_journal_and_seals_full_truncated_output() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("parent.db");
    let answer = "\"🦀\n".repeat(3000);
    let p = Arc::new(ScriptedProvider::new([
        delegate(json!({"prompt":"remember the first task"})),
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
    let id = view["child_id"].as_str().unwrap();
    let journal = std::path::PathBuf::from(view["journal"].as_str().unwrap());
    assert_eq!(
        journal.parent(),
        Some(dir.path().canonicalize().unwrap().as_path())
    );
    assert!(
        journal
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with(&format!("-{id}.db"))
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
    assert_eq!(next["child_id"], id);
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
