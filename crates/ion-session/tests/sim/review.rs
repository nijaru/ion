use super::*;

#[test]
fn delayed_stop_cannot_cross_sessions_turns_or_recovery() {
    let mut j = MemJournal::new(sid());
    run(&mut j, submit("first"));
    let original = ExecutionId::current(&j.head().unwrap()).unwrap();
    let stop = |target| Event::StopRequested {
        target,
        wall_ms: WallMs(120),
    };
    let other = ExecutionId {
        session_id: SessionId("other".into()),
        ..original.clone()
    };
    assert!(matches!(
        plan(&j, stop(other)),
        Err(MachineError::InvalidEvent(_))
    ));
    let mut j = j.reopen();
    let resumed = run(&mut j, resume("model"));
    assert_eq!(
        plan(&j, stop(original.clone())),
        Err(MachineError::StaleGeneration)
    );
    let current = ExecutionId::current(&j.head().unwrap()).unwrap();
    finish(&mut j, model(&resumed));
    assert_eq!(plan(&j, stop(current)), Err(MachineError::NoActiveTurn));
    let second = model(&run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("second"),
            authority: auth("model"),
            wall_ms: WallMs(130),
        },
    ));
    assert!(matches!(
        plan(&j, stop(original)),
        Err(MachineError::StaleTurn { .. })
    ));
    finish(&mut j, second);
}

#[test]
fn model_completion_after_stop_never_dispatches_tools() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("start")));
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: msg("keep going"),
            wall_ms: WallMs(105),
        },
    );
    let target = ion_session::ExecutionId::current(&j.head().unwrap()).unwrap();
    let stop = run(
        &mut j,
        Event::StopRequested {
            target,
            wall_ms: WallMs(110),
        },
    );
    assert_eq!(stop.effect, Some(Effect::CancelActive { turn: TurnId(1) }));
    assert_eq!(stop.settled, None);

    let text = ContentPart::Text("partial answer".into());
    let step = run(
        &mut j,
        done(
            attempt,
            StopReason::ToolUse,
            vec![text.clone(), reasoning(), call()],
        ),
    );
    assert!(step.effect.is_none());
    assert_eq!(step.settled, Some(TurnOutcome::Stopped));
    let records = j.all_records().unwrap();
    let [
        Record {
            entry: Entry::AssistantCommitted { msg, .. },
            ..
        },
        Record {
            entry:
                Entry::TurnEnded {
                    outcome: TurnOutcome::Stopped,
                    wall_ms: WallMs(130),
                    ..
                },
            ..
        },
    ] = &records[records.len() - 2..]
    else {
        panic!("expected assistant text and Stopped");
    };
    assert_eq!(msg.parts, [text]);
    assert!(
        !records
            .iter()
            .any(|rec| matches!(rec.entry, Entry::ToolIntent { .. }))
    );
    let head = j.head().unwrap();
    assert!(head.active.is_none());
    assert_eq!(head.last_activity_ms, Some(WallMs(130)));
}

#[test]
fn model_completions_cannot_cross_turns_with_the_same_attempt() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("first")));
    finish(&mut j, attempt);
    let next = model(&run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("second"),
            authority: auth("model"),
            wall_ms: WallMs(150),
        },
    ));
    assert_eq!(next, attempt);
    for ev in [
        done(attempt, StopReason::EndTurn, vec![]),
        Event::ModelFailed {
            turn: TurnId(1),
            attempt,
            err: ion_ai::WireError::Transport("late".into()),
            wall_ms: WallMs(151),
        },
    ] {
        assert_eq!(
            plan(&j, ev),
            Err(MachineError::StaleTurn {
                expected: TurnId(1),
                active: Some(TurnId(2)),
            })
        );
    }
    assert_eq!(
        plan(
            &j,
            Event::ModelFailed {
                turn: TurnId(2),
                attempt: AttemptId(2),
                err: ion_ai::WireError::Transport("late".into()),
                wall_ms: WallMs(151),
            }
        ),
        Err(MachineError::StaleAttempt)
    );
    finish(&mut j, next);
}

#[test]
fn filtered_or_other_terminal_responses_never_dispatch_tools() {
    for stop in [
        StopReason::ContentFilter,
        StopReason::Other("blocked".into()),
    ] {
        let mut j = MemJournal::new(sid());
        let attempt = model(&run(&mut j, submit("start")));
        let step = run(&mut j, done(attempt, stop, vec![call()]));
        assert!(step.effect.is_none());
        assert!(matches!(step.settled, Some(TurnOutcome::Failed(_))));
        assert!(
            !j.all_records()
                .unwrap()
                .iter()
                .any(|rec| matches!(rec.entry, Entry::ToolIntent { .. }))
        );
    }
}

#[test]
fn nested_only_authority_cannot_plan_or_commit_a_direct_call() {
    let mut j = MemJournal::new(sid());
    let tool = ion_ai::ToolSpec {
        name: "tool".into(),
        description: String::new(),
        schema: json!({"type":"object"}),
    };
    let authority = auth_with("model", tool.schema_hash().unwrap(), ReplayPolicy::Unsafe);
    let attempt = model(&run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("start"),
            authority,
            wall_ms: WallMs(100),
        },
    ));
    let ctx = ion_ai::ModelContext {
        source: route("provider"),
        system: vec![],
        nested: vec![tool.name.clone()],
        tools: vec![tool],
        disabled: vec![],
        inline_tools: false,
        inline_settings: false,
        validated_tools: false,
        effort: None,
        max_output: 512,
    };
    j.commit(CommitPlan::new(
        &j.head().unwrap(),
        vec![Entry::ModelContext {
            turn: TurnId(1),
            attempt,
            change: Some(Box::new(ion_ai::ContextChange::Checkpoint(ctx))),
        }],
    ))
    .unwrap();
    let mut direct = j.head().unwrap();
    direct.model_context = None;
    let mut forged = TurnMachine::step(&direct, None, batch(attempt, 1))
        .unwrap()
        .into_plan()
        .unwrap();
    assert!(j.commit(forged.clone()).is_err());
    forged.entries.truncate(1);
    assert!(j.commit(forged).is_err());
    assert!(matches!(
        plan(&j, batch(attempt, 1)),
        Err(MachineError::InvalidEvent(_))
    ));
}

#[test]
fn direct_provider_cannot_dispatch_a_refused_or_unidentified_call() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("start")));
    let before = j.head().unwrap();
    let refusal = ContentPart::ResponsesText {
        text: "No.".into(),
        refusal: true,
        replay: None,
    };
    let mut unidentified = call();
    if let ContentPart::ToolCall { id, .. } = &mut unidentified {
        id.clear();
    }
    for parts in [vec![call(), refusal], vec![unidentified]] {
        for stop in [StopReason::ToolUse, StopReason::EndTurn] {
            assert!(matches!(
                plan(&j, done(attempt, stop, parts.clone())),
                Err(MachineError::InvalidEvent(_))
            ));
        }
    }
    assert_eq!(j.head().unwrap(), before);
}

#[test]
fn undeclared_tool_rejects_the_entire_batch() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("start")));
    let mut unknown = call();
    if let ContentPart::ToolCall { name, .. } = &mut unknown {
        *name = "undeclared".into();
    }
    let before = j.head().unwrap();
    for stop in [StopReason::ToolUse, StopReason::EndTurn] {
        assert!(matches!(
            plan(&j, done(attempt, stop, vec![call(), unknown.clone()])),
            Err(MachineError::InvalidEvent(_))
        ));
    }
    assert_eq!(j.head().unwrap(), before);
    assert_eq!(j.all_records().unwrap().len(), 2);
}

#[test]
fn stopping_requires_matching_execution_before_settlement() {
    let mut j = MemJournal::new(sid());
    let authority = auth_with("model", [0; 32], ReplayPolicy::Idempotent);
    let attempt = model(&run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("start"),
            authority: authority.clone(),
            wall_ms: WallMs(100),
        },
    ));
    let step = run(&mut j, batch(attempt, 1));
    let old = &calls(&step)[0];
    let target = ion_session::ExecutionId::current(&j.head().unwrap()).unwrap();
    run(
        &mut j,
        Event::StopRequested {
            target,
            wall_ms: WallMs(130),
        },
    );
    let before = j.head().unwrap();
    let resume = |generation| Event::Resume {
        target: ExecutionId {
            session_id: sid(),
            turn: TurnId(1),
            generation,
        },
        authority: authority.clone(),
        wall_ms: WallMs(140),
    };
    assert_eq!(plan(&j, resume(0)), Err(MachineError::StaleGeneration));
    assert_eq!(j.head().unwrap(), before);
    let step = run(&mut j, resume(old.generation));
    assert!(step.effect.is_none());
    assert_eq!(step.settled, Some(TurnOutcome::Stopped));
    assert!(
        j.all_records()
            .unwrap()
            .iter()
            .any(|rec| matches!(rec.entry,
                Entry::ToolResult { occ, status: ToolStatus::Unknown, .. } if occ == old.occ
            ))
    );
}

#[test]
fn journal_transitions_and_key_scope_match_on_both_backends() {
    check_journal(MemJournal::new(sid()));
    #[cfg(feature = "sqlite")]
    check_journal(SqliteJournal::in_memory(sid()).unwrap());
}

fn check_journal(mut j: impl Journal) {
    let before = j.head().unwrap();
    let other = MemJournal::new(SessionId("another-session".into()));
    let foreign = plan(&other, submit("first")).unwrap();
    assert!(matches!(
        foreign.commit(&mut j),
        Err(JournalError::InvalidTransition(_))
    ));
    assert_eq!(j.head().unwrap(), before);
    let step = plan(&j, submit("first")).unwrap();
    let start = step.into_plan().unwrap();
    let mut illegal = start.clone();
    illegal.entries.push(Entry::TurnEnded {
        turn: TurnId(1),
        outcome: TurnOutcome::Completed,
        wall_ms: WallMs(101),
    });
    assert!(matches!(
        j.commit(illegal),
        Err(JournalError::InvalidTransition(_))
    ));
    assert_eq!(j.head().unwrap(), before);
    assert!(j.all_records().unwrap().is_empty());

    let CommitOutcome::Applied(records) = j.commit(start.clone()).unwrap() else {
        panic!("first admission was not applied");
    };
    assert_eq!(records, j.all_records().unwrap());
    assert_eq!(records.last().unwrap().seq, Seq(2));
    assert!(matches!(
        j.commit(start).unwrap(),
        CommitOutcome::Existing(KeyReceipt { seq: Seq(1), .. })
    ));
    finish(&mut j, AttemptId(1));
    run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("second"),
            authority: auth("model"),
            wall_ms: WallMs(145),
        },
    );

    let key = RequestKey("request".into());
    let turn = TurnId(2);
    let input = msg("first");
    let wall_ms = WallMs(150);
    assert_eq!(
        plan(
            &j,
            Event::Steer {
                turn,
                key: Some(key.clone()),
                input: input.clone(),
                wall_ms
            }
        ),
        Err(MachineError::KeyConflict(key.clone()))
    );
    let before = j.head().unwrap();
    assert_eq!(
        j.commit(CommitPlan::new(
            &before,
            vec![Entry::SteerAdmitted {
                turn,
                key: Some(key.clone()),
                input,
                wall_ms
            }]
        )),
        Err(JournalError::KeyConflict { key })
    );
    assert_eq!(j.head().unwrap(), before);
}
