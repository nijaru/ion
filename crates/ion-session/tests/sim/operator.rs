use super::*;

fn operator(include_in_context: bool) -> Event {
    Event::Operator {
        call: OperatorCall {
            tool: "tool".into(),
            args: json!({"command": if include_in_context { "shared command" } else { "local command" }}),
            include_in_context,
        },
        authority: auth("model"),
        wall_ms: WallMs(100),
    }
}

#[test]
fn legacy_operator_control_keeps_raw_input_out_of_the_label() {
    let old = json!({
        "kind": "operator_started", "turn": 1, "wall_ms": 100,
        "call": {"tool":"bash", "args":{"command_id":"job", "stdin":"private"}, "include_in_context":true}
    });
    let entry: Entry = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(&entry).unwrap(), old);
    let mut view = Transcript::new();
    assert!(view.apply(&Record { seq: Seq(1), entry }));
    assert_eq!(
        view.items()[0].kind,
        ItemKind::Operator("Command job · send input".into())
    );
}

#[test]
fn operator_admission_requires_a_committed_unsafe_intent() {
    let mut j = MemJournal::new(sid());
    let step = plan(&j, operator(true)).unwrap();
    let mut cut = step.into_plan().unwrap();
    cut.entries.pop().unwrap();
    assert!(matches!(
        j.commit(cut),
        Err(JournalError::InvalidTransition(_))
    ));
    assert_eq!(j.head().unwrap().rev, Seq(0));
    let step = run(&mut j, operator(true));
    let call = &calls(&step)[0];
    assert_eq!(
        call.occ,
        OccurrenceId {
            seq: Seq(1),
            idx: 0
        }
    );
    assert_eq!(call.replay, ReplayPolicy::Unsafe);

    assert!(
        j.head()
            .unwrap()
            .active
            .unwrap()
            .in_flight_attempt
            .is_none()
    );
    assert!(matches!(
        plan(
            &j,
            Event::Steer {
                turn: TurnId(1),
                key: None,
                input: msg("not a shell argument"),
                wall_ms: WallMs(110),
            }
        ),
        Err(MachineError::TurnActive(_))
    ));
    let step = run(&mut j, resume("model"));
    assert!(step.effect.is_none(), "recovery must not run anything");
    assert!(j.head().unwrap().active.is_none());
    assert!(j.all_records().unwrap().iter().any(|r| matches!(
        r.entry,
        Entry::ToolResult {
            status: ToolStatus::Unknown,
            ..
        }
    )));
}

#[cfg(feature = "sqlite")]
#[test]
fn operator_turn_does_not_replace_the_model_binding_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("saved.db");
    let mut journal = SqliteJournal::open_new(&path, sid()).unwrap();
    let history = SqliteHistory::open(&path).unwrap();
    assert_eq!(history.reopen_state().unwrap().model, None);
    let turn = run(&mut journal, submit("hello"));
    finish(&mut journal, model(&turn));
    let mut shell = operator(false);
    if let Event::Operator { authority, .. } = &mut shell {
        *authority = auth("not-used-for-inference");
    }
    let step = run(&mut journal, shell);
    run(&mut journal, observe(&calls(&step)[0], "", None));
    drop(journal);
    assert_eq!(
        history.reopen_state().unwrap().model.as_ref(),
        Some(auth("model").model())
    );
}

#[test]
fn command_evidence_survives_repeated_cuts_without_private_output_or_unbounded_growth() {
    let mut j = MemJournal::new(sid());
    let cfg = super::compaction::tight(8192);
    let authority = Authority::new(
        auth("model").model().clone(),
        vec![ToolFingerprint {
            name: "bash".into(),
            schema_hash: [0; 32],
            implementation_hash: [0; 32],
            replay: ReplayPolicy::Unsafe,
        }],
        [0; 32],
    );
    for i in 0..9 {
        let shared = i != 4;
        let step = run(
            &mut j,
            Event::Operator {
                call: OperatorCall {
                    tool: "bash".into(),
                    args: json!({"command":format!("check-{i}")}),
                    include_in_context: shared,
                },
                authority: authority.clone(),
                wall_ms: WallMs(100),
            },
        );
        let result = observe(
            &calls(&step)[0],
            &format!("{}end-{i}", "界".repeat(500)),
            None,
        );
        run(&mut j, result);
        if i == 3 || i == 5 || i == 8 {
            let records = j.all_records().unwrap();
            let plan = prepare_compaction_prefix(&records, &cfg, None).unwrap();
            assert!(plan.recent.len() <= 6);
            assert!(
                plan.recent
                    .iter()
                    .all(|n| n.target != "check-4" && !n.excerpt.contains("end-4"))
            );
            assert_eq!(plan.recent.last().unwrap().target, format!("check-{i}"));
            assert!(
                plan.recent
                    .last()
                    .unwrap()
                    .excerpt
                    .ends_with(&format!("end-{i}"))
            );
            assert!(
                plan.recent
                    .iter()
                    .any(|n| n.target == format!("check-{}", if i == 5 { 3 } else { i - 1 }))
            );
            super::compaction::cut(&mut j, &cfg);
        }
    }
    let projected = project_messages(&j.all_records().unwrap(), &route("provider"), &cfg);
    let text = projected.messages[0].parts[0].text().unwrap();
    assert!(!text.contains("end-4") && !text.contains("check-4"));
    assert_eq!(text.matches("end-8").count(), 1);
    assert!(!text.contains("end-0"));
}

#[test]
fn incremental_context_matches_full_history_through_cuts_and_operator_recovery() {
    use std::borrow::Cow;

    let mut j = MemJournal::new(sid());
    let mut cfg = super::compaction::tight(8192);
    for output in ["first", "second", "retained"] {
        let step = run(&mut j, operator(true));
        run(&mut j, observe(&calls(&step)[0], output, None));
    }
    // Both cuts precede the first checkpoint's own sequence number.
    for keep in [2, 1] {
        cfg.keep_recent_turns = keep;
        super::compaction::cut(&mut j, &cfg);
    }
    let before = j.head().unwrap().rev;
    let start = plan(&j, operator(false)).unwrap();
    j.fail_next_uncertain();
    assert!(matches!(
        start.commit(&mut j),
        Err(JournalError::CommitUncertain(_))
    ));
    let mut j = j.reopen();
    let target = ExecutionId::current(&j.head().unwrap()).unwrap();
    let recovered = run(
        &mut j,
        Event::Resume {
            target,
            authority: auth("model"),
            wall_ms: WallMs(120),
        },
    );
    assert!(recovered.effect.is_none());
    let after = j.head().unwrap().rev;
    let step = run(&mut j, submit("continue"));
    finish(&mut j, model(&step));

    let history = j.all_records().unwrap();
    let source = route("provider");
    let mut index = context::Index::default();
    for (i, rec) in history.iter().enumerate() {
        index.apply(Cow::Borrowed(rec));
        assert_eq!(
            context::project_with_usage(
                index.records(),
                &source,
                &cfg,
                0,
                index.usage_since(&source)
            ),
            context::project_with_usage(&history[..=i], &source, &cfg, 0, Seq(0)),
            "at {:?}",
            rec.seq
        );
    }
    assert!(
        index
            .records()
            .iter()
            .all(|r| r.seq <= before || r.seq > after)
    );
    assert_eq!(
        index
            .records()
            .iter()
            .filter(|r| matches!(r.entry, Entry::Compaction { .. }))
            .count(),
        1
    );
    let mut rebuilt = context::Index::default();
    for rec in j.reopen().all_records().unwrap() {
        rebuilt.apply(Cow::Owned(rec));
    }
    assert_eq!(rebuilt.records(), index.records());
    assert_eq!(rebuilt.usage_since(&source), index.usage_since(&source));
}

#[test]
fn operator_output_is_user_context_only_when_included() {
    let mut j = MemJournal::new(sid());
    for include in [false, true] {
        let step = run(&mut j, operator(include));
        let call = calls(&step)[0].clone();
        let done = run(
            &mut j,
            Event::ToolObserved {
                evidence: Default::default(),
                generation: call.generation,
                occ: call.occ,
                call_id: call.call_id,
                tool: call.tool,
                status: ToolStatus::Ok,
                model_view: if include {
                    "shared output"
                } else {
                    "local output"
                }
                .into(),
                artifact: None,
                compact: None,
                scratch: None,
                images: Vec::new(),
                wall_ms: WallMs(110),
            },
        );
        assert_eq!(done.settled, Some(TurnOutcome::Completed));
        assert!(
            done.effect.is_none(),
            "operator settlement must not call a model"
        );
    }
    let records = j.all_records().unwrap();
    let cfg = ContextConfig {
        max_input_bytes: 4096,
        reply_reserve_bytes: 1024,
        keep_recent_turns: 0,
    };
    let p = route("provider");
    let out = project_messages(&records, &p, &cfg);
    assert_eq!(out.messages.len(), 1);
    assert_eq!(out.messages[0].role, Role::User);
    let text = out.messages[0].parts[0].text().unwrap();
    assert!(
        text.contains("shared command") && text.contains("shared output"),
        "{text}"
    );
    assert!(!text.contains("local"), "{text}");
    let hidden = &records[..5];
    assert!(prepare_compaction_prefix(hidden, &cfg, None).is_none());
    let planned = prepare_compaction_prefix(&records, &cfg, None).unwrap();
    assert_eq!(planned.messages_to_summarize, out.messages);
    let Entry::Compaction { summary, .. } = plan_compaction(&records, &p, &cfg, 0).unwrap() else {
        panic!("not a compaction")
    };
    assert!(
        summary.contains("shared output") && !summary.contains("local"),
        "{summary}"
    );
}
