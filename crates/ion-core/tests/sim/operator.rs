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
fn operator_admission_requires_a_committed_unsafe_intent() {
    let mut j = MemJournal::new(sid());
    let step = plan(&j, operator(true)).unwrap();
    let call = &calls(&step)[0];
    assert_eq!(
        call.occ,
        OccurrenceId {
            seq: Seq(1),
            idx: 0
        }
    );
    assert_eq!(call.replay, ReplayPolicy::Unsafe);
    let mut cut = step.plan.unwrap();
    let intent = cut.entries.pop().unwrap();
    assert!(matches!(
        j.commit(cut.clone()),
        Err(JournalError::InvalidTransition(_))
    ));
    assert_eq!(j.head().unwrap().rev, Seq(0));
    cut.entries.push(intent);
    j.commit(cut).unwrap();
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
    assert!(step.effects.is_empty(), "recovery must not run anything");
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
fn operator_output_is_user_context_only_when_included() {
    let mut j = MemJournal::new(sid());
    for include in [false, true] {
        let step = run(&mut j, operator(include));
        let call = calls(&step)[0].clone();
        let done = run(
            &mut j,
            Event::ToolObserved {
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
                images: Vec::new(),
                wall_ms: WallMs(110),
            },
        );
        assert_eq!(done.settled, Some(TurnOutcome::Completed));
        assert!(
            done.effects.is_empty(),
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
