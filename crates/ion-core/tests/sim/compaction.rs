use super::*;

fn submit(text: &str) -> Event {
    Event::Submit {
        key: None,
        input: msg(text),
        authority: auth("model"),
        wall_ms: WallMs(100),
    }
}

#[test]
fn planner_advances_past_old_summary_and_keeps_pins_recent_turn_and_steering() {
    let mut j = MemJournal::new(sid());
    let a = model(&run(&mut j, submit("previous work")));
    finish(&mut j, a);
    let prior = j.head().unwrap().rev;
    let pin = "Keep API names exactly as written.\n";
    j.commit(CommitPlan {
        expected_rev: prior,
        entries: vec![Entry::Compaction {
            covered_through: prior,
            summary: "Earlier decision".into(),
            pinned: vec![pin.into()],
        }],
    })
    .unwrap();
    let a = model(&run(
        &mut j,
        submit(&format!("Find files. {}", "旧".repeat(2000))),
    ));
    let step = run(
        &mut j,
        done_for(TurnId(2), a, StopReason::ToolUse, vec![call()]),
    );
    let span = ArtifactRef {
        id: ArtifactId("files".into()),
        bytes: 6,
        sha256: [0; 32],
        complete: true,
    };
    let next = run(
        &mut j,
        observe(&calls(&step)[0], "Found files.", Some(span)),
    );
    run(
        &mut j,
        done_for(
            TurnId(2),
            model(&next),
            StopReason::EndTurn,
            vec![ContentPart::Text("Use src/lib.rs.".into())],
        ),
    );
    let cut = j.head().unwrap().rev;

    let recent = msg("recent request");
    let mut a = model(&run(&mut j, submit("recent request")));
    for text in [
        "recent result remained verbatim ".repeat(5),
        "last result".into(),
    ] {
        let step = run(
            &mut j,
            done_for(TurnId(3), a, StopReason::ToolUse, vec![call()]),
        );
        a = model(&run(&mut j, observe(&calls(&step)[0], &text, None)));
    }
    run(
        &mut j,
        done_for(
            TurnId(3),
            a,
            StopReason::EndTurn,
            vec![ContentPart::Text("Recent answer".into())],
        ),
    );
    let active = msg("  Do not change the API.\n");
    run(&mut j, submit("  Do not change the API.\n"));
    let steer = msg("Also preserve old behavior.");
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(4),
            key: None,
            input: steer.clone(),
            wall_ms: WallMs(140),
        },
    );

    let cfg = projection::config(1400);
    let provider = ProviderId("provider".into());
    let records = j.all_records().unwrap();
    let before = project_with_envelope(&records, &provider, &cfg, 37);
    assert!(before.needs_compaction);
    let entry = plan_compaction(&records, &provider, &cfg, 37).unwrap();
    assert_eq!(
        plan_compaction(&records, &provider, &cfg, 37),
        Some(entry.clone())
    );
    let Entry::Compaction {
        covered_through,
        summary,
        pinned,
    } = &entry
    else {
        unreachable!()
    };
    assert_eq!(*covered_through, cut);
    assert_eq!(*pinned, [pin]);
    for phrase in [
        "Earlier decision",
        "Find files.",
        "Artifact files",
        "Found files.",
        "Use src/lib.rs.",
    ] {
        assert!(summary.contains(phrase), "{summary}");
    }
    j.commit(CommitPlan {
        expected_rev: j.head().unwrap().rev,
        entries: vec![entry],
    })
    .unwrap();
    let records = j.all_records().unwrap();
    let after = project_with_envelope(&records, &provider, &cfg, 37);
    assert!(!after.needs_compaction);
    let start = before
        .messages
        .iter()
        .position(|msg| *msg == recent)
        .unwrap();
    assert_eq!(after.messages[1..], before.messages[start..]);
    assert!(after.messages.ends_with(&[active, steer]));
    assert_eq!(plan_compaction(&records, &provider, &cfg, 37), None);
}

#[test]
fn settled_signed_turn_can_be_covered_and_active_signed_turn_cannot() {
    let mut j = MemJournal::new(sid());
    let a = model(&run(&mut j, submit(&"first".repeat(800))));
    finish(&mut j, a);
    let first = j.head().unwrap().rev;
    let a = model(&run(&mut j, submit("signed")));
    run(
        &mut j,
        done_for(TurnId(2), a, StopReason::EndTurn, vec![reasoning()]),
    );
    let second = j.head().unwrap().rev;
    let a = model(&run(&mut j, submit("now")));
    let sig = reasoning();
    run(
        &mut j,
        done_for(TurnId(3), a, StopReason::ToolUse, vec![sig.clone(), call()]),
    );
    let cfg = ContextConfig {
        keep_recent_turns: 0,
        ..projection::config(1000)
    };
    let records = j.all_records().unwrap();
    let provider = ProviderId("provider".into());
    for (keep_recent_turns, cut) in [(1, first), (0, second)] {
        let cfg = ContextConfig {
            keep_recent_turns,
            ..cfg.clone()
        };
        assert!(matches!(
            plan_compaction(&records, &provider, &cfg, 0),
            Some(Entry::Compaction { covered_through, .. }) if covered_through == cut
        ));
    }
    let entry = plan_compaction(&records, &provider, &cfg, 0).unwrap();
    j.commit(CommitPlan {
        expected_rev: j.head().unwrap().rev,
        entries: vec![entry],
    })
    .unwrap();
    let records = j.all_records().unwrap();
    let own = project_messages(&records, &provider, &cfg);
    assert_eq!(own.messages[1], msg("now"));
    assert_eq!(own.messages[2].parts, [sig, call()]);
    let foreign = project_messages(&records, &ProviderId("other".into()), &cfg);
    assert_eq!(
        foreign.messages[2].parts[0],
        ContentPart::Reasoning {
            text: "private analysis".into(),
            sig: None,
        }
    );
    assert!(plan_compaction(&records, &provider, &cfg, 0).is_none());
}

#[test]
fn empty_max_tokens_settles_without_an_assistant_message() {
    let mut j = MemJournal::new(sid());
    let a = model(&run(&mut j, submit("start")));
    let step = run(
        &mut j,
        done(a, StopReason::MaxTokens, vec![reasoning(), call()]),
    );
    assert_eq!(step.settled, Some(TurnOutcome::MaxTokens));
    assert!(step.effects.is_empty());
    assert!(j.head().unwrap().active.is_none());
    assert!(!j.all_records().unwrap().iter().any(|rec| matches!(
        rec.entry,
        Entry::AssistantCommitted { .. } | Entry::ToolIntent { .. }
    )));
}

#[test]
fn compaction_plan_merges_file_lists_and_summarizes_only_the_new_prefix() {
    let mut j = MemJournal::new(sid());
    let a = model(&run(&mut j, submit("old turn")));
    finish(&mut j, a);
    let prior = j.head().unwrap().rev;
    let auth = Authority::new(
        auth("model").model().clone(),
        ["read", "grep", "find", "ls", "edit", "write"]
            .map(|name| ToolFingerprint {
                name: name.into(),
                schema_hash: [0; 32],
                replay: ReplayPolicy::Unsafe,
            })
            .to_vec(),
        [0; 32],
    );
    let a = model(&run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("new turn"),
            authority: auth,
            wall_ms: WallMs(10),
        },
    ));
    let tools = ["read", "grep", "find", "ls", "edit", "write"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| ContentPart::ToolCall {
            id: i.to_string(),
            name: name.into(),
            args: json!({"path": match i { 0 => "unread", 1..=3 => "shared", 4 => "unchanged", _ => "created" }}),
            replay: None,
        })
        .collect();
    let step = run(&mut j, done_for(TurnId(2), a, StopReason::ToolUse, tools));
    j.commit(CommitPlan {
        expected_rev: j.head().unwrap().rev,
        entries: vec![Entry::Compaction {
            covered_through: prior,
            summary: "## Read Files\n- prior\n\n## Modified Files\n- written".into(),
            pinned: vec!["Exact pin".into()],
        }],
    })
    .unwrap();
    let mut next = step.clone();
    for call in calls(&step) {
        let mut result = observe(call, "ok", None);
        if matches!(call.tool.as_str(), "read" | "edit")
            && let Event::ToolObserved {
                status, model_view, ..
            } = &mut result
        {
            *status = ToolStatus::Error;
            *model_view = "path does not exist".into();
        }
        next = run(&mut j, result);
    }
    run(
        &mut j,
        done_for(
            TurnId(2),
            model(&next),
            StopReason::EndTurn,
            vec![ContentPart::Text("done".into())],
        ),
    );
    let cut = j.head().unwrap().rev;
    run(&mut j, submit("active"));
    let cfg = ContextConfig {
        keep_recent_turns: 0,
        ..projection::config(4000)
    };
    let records = j.all_records().unwrap();
    let plan = prepare_compaction_prefix(
        &records,
        &ProviderId("provider".into()),
        &cfg,
        Some("Keep paths"),
    )
    .unwrap();
    assert_eq!(plan.covered_through, cut);
    assert_eq!(plan.pinned, ["Exact pin"]);
    assert_eq!(plan.custom_instructions.as_deref(), Some("Keep paths"));
    assert_eq!(plan.read_files, ["prior", "shared"]);
    assert_eq!(plan.modified_files, ["created", "written"]);
    let Some(Entry::Compaction {
        summary: fallback, ..
    }) = plan_compaction(&records, &ProviderId("provider".into()), &cfg, 0)
    else {
        panic!("expected local fallback")
    };
    assert!(fallback.contains("\"created\"") && fallback.contains("\"shared\""));
    assert!(!fallback.contains("\"unchanged\"") && !fallback.contains("\"unread\""));
    assert_eq!(plan.messages_to_summarize.first(), Some(&msg("new turn")));
    assert!(!plan.messages_to_summarize.contains(&msg("active")));
    let mut summary = "## Read Files\n- prior\n\n## Modified Files\n- `written`".to_owned();
    plan.append_file_lists(&mut summary);
    assert_eq!(summary.matches("written").count(), 1);
    assert_eq!(summary.matches("prior").count(), 1);
    assert_eq!(summary.matches("Read Files").count(), 1);
    assert!(summary.contains("\"shared\""));
}

#[test]
fn context_usage_anchors_to_reported_usage_and_reestimates_after_compaction() {
    let provider = ProviderId("provider".into());
    let cfg = projection::config(4000);
    let mut j = MemJournal::new(sid());
    let a = model(&run(&mut j, submit("first")));
    let mut ev = done(
        a,
        StopReason::EndTurn,
        vec![ContentPart::Text("answer".into())],
    );
    if let Event::ModelDone { resp, .. } = &mut ev {
        resp.usage = Some(ion_wire::Usage {
            input: 100,
            output: 20,
            cache_read: 30,
            cache_write: 40,
        });
    }
    run(&mut j, ev);
    let cut = j.head().unwrap().rev;
    let records = j.all_records().unwrap();
    assert_eq!(
        estimate_context_tokens(&records, &provider, &cfg, 500),
        ContextUsage {
            tokens: 120,
            from_usage: true,
            estimated_bytes: 0,
        }
    );
    run(&mut j, submit("trailing"));
    let records = j.all_records().unwrap();
    let out = estimate_context_tokens(&records, &provider, &cfg, 500);
    let bytes = serde_json::to_vec(&[msg("trailing")]).unwrap().len();
    assert_eq!(out.estimated_bytes, bytes);
    assert_eq!(out.tokens, 120 + (bytes as u64 * 2).div_ceil(7));
    assert!(
        !estimate_context_tokens(&records, &ProviderId("foreign".into()), &cfg, 500).from_usage
    );
    j.commit(CommitPlan {
        expected_rev: j.head().unwrap().rev,
        entries: vec![Entry::Compaction {
            covered_through: cut,
            summary: "summary".into(),
            pinned: vec![],
        }],
    })
    .unwrap();
    let records = j.all_records().unwrap();
    let out = estimate_context_tokens(&records, &provider, &cfg, 500);
    assert!(!out.from_usage);
    assert_eq!(
        out.estimated_bytes,
        project_with_envelope(&records, &provider, &cfg, 500).estimated_bytes
    );
}
