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
fn signed_turn_blocks_a_cut_for_its_provider() {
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
    run(&mut j, submit("now"));
    let cfg = ContextConfig {
        keep_recent_turns: 0,
        ..projection::config(1000)
    };
    let records = j.all_records().unwrap();
    for (provider, cut) in [("provider", first), ("other", second)] {
        assert!(matches!(
            plan_compaction(&records, &ProviderId(provider.into()), &cfg, 0),
            Some(Entry::Compaction { covered_through, .. }) if covered_through == cut
        ));
    }
    assert!(plan_compaction(&records, &ProviderId("provider".into()), &cfg, 990).is_none());
}
