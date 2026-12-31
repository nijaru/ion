use super::*;

#[test]
fn user_admission_rejects_provider_parts_even_in_raw_plans() {
    for part in [
        call(),
        reasoning(),
        ContentPart::ToolResult {
            call_id: "fake".into(),
            name: "tool".into(),
            text: "done".into(),
            images: vec![],
            is_error: false,
        },
    ] {
        let mut j = MemJournal::new(sid());
        let mut input = msg("user");
        input.parts.push(part);
        for steering in [false, true] {
            let event = |input| {
                if steering {
                    Event::Steer {
                        turn: TurnId(1),
                        key: None,
                        input,
                        wall_ms: WallMs(1),
                    }
                } else {
                    Event::Submit {
                        key: None,
                        input,
                        authority: auth("model"),
                        wall_ms: WallMs(1),
                    }
                }
            };
            let head = j.head().unwrap();
            assert!(matches!(
                plan(&j, event(input.clone())),
                Err(MachineError::InvalidEvent(_))
            ));
            let mut raw = plan(&j, event(msg("ok"))).unwrap().into_plan().unwrap();
            match &mut raw.entries[0] {
                Entry::TurnStarted { input: body, .. }
                | Entry::SteerAdmitted { input: body, .. } => *body = input.clone(),
                _ => unreachable!(),
            }
            assert!(matches!(
                j.commit(raw),
                Err(JournalError::InvalidTransition(_))
            ));
            assert_eq!(j.head().unwrap(), head);
            run(&mut j, event(msg("ok")));
        }
    }
}

#[test]
fn image_requirement_is_an_admission_property_not_a_media_guess() {
    let image = ion_ai::ImageData {
        media_type: "image/png".into(),
        data_b64: "AQI=".into(),
    };
    let mut input = msg("inspect");
    input.parts.push(ContentPart::Image(image.clone()));
    for (event, expected, tag) in [
        (
            Event::Submit {
                key: None,
                input,
                authority: auth("model"),
                wall_ms: WallMs(1),
            },
            UserPrompt::Standard,
            "user",
        ),
        (
            Event::SubmitImage {
                text: "inspect".into(),
                image,
                authority: auth("model"),
                wall_ms: WallMs(1),
            },
            UserPrompt::RequireImage,
            "user_image",
        ),
    ] {
        let mut j = MemJournal::new(sid());
        run(&mut j, event);
        let records = j.all_records().unwrap();
        assert_eq!(
            serde_json::to_value(&records[0].entry).unwrap()["origin"],
            tag
        );
        assert_eq!(
            j.head().unwrap().active.unwrap().user_prompt(),
            Some(expected)
        );
    }
    let mut j = MemJournal::new(sid());
    let mut raw = plan(&j, submit("no image")).unwrap().into_plan().unwrap();
    let Entry::TurnStarted { origin, key, .. } = &mut raw.entries[0] else {
        unreachable!()
    };
    *key = None;
    *origin = PromptOrigin::User(UserPrompt::RequireImage);
    assert!(matches!(
        j.commit(raw),
        Err(JournalError::InvalidTransition(_))
    ));
}

#[test]
fn supplied_facts_must_cover_exactly_the_proposed_calls() {
    let mut j = MemJournal::new(sid());
    let operator = || Event::Operator {
        call: OperatorCall {
            tool: "tool".into(),
            args: json!({}),
            include_in_context: false,
        },
        authority: auth("model"),
        wall_ms: WallMs(1),
    };
    for n in [0, 1, 2] {
        assert_eq!(
            plan(&j, operator())
                .unwrap()
                .with_tool_facts(vec![ToolFacts::Other; n])
                .is_ok(),
            n == 1
        );
    }
    let attempt = model(&run(&mut j, submit("go")));
    for n in 0..=3 {
        assert_eq!(
            plan(&j, batch(attempt, 2))
                .unwrap()
                .with_tool_facts(vec![ToolFacts::Other; n])
                .is_ok(),
            n == 2
        );
    }
}

#[test]
fn malformed_batch_never_creates_intents() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("go")));
    let mut bad = call();
    if let ContentPart::ToolCall { args, .. } = &mut bad {
        *args = json!([1]);
    }
    let rev = j.head().unwrap().rev;
    for parts in [
        vec![call(), call()],
        vec![bad],
        (0..129).map(named_call).collect(),
    ] {
        assert!(matches!(
            plan(&j, done(attempt, StopReason::ToolUse, parts)),
            Err(MachineError::InvalidEvent(_))
        ));
        assert_eq!(j.head().unwrap().rev, rev);
    }
}

#[test]
fn recovery_checks_session_and_execution_scope_and_marks_nested_custody_unknown() {
    let mut j = MemJournal::new(sid());
    let spec = ToolFingerprint {
        name: "tool".into(),
        schema_hash: [0; 32],
        implementation_hash: [0; 32],
        replay: ReplayPolicy::Idempotent,
    };
    let auth = |scope| {
        Authority::new(
            super::auth("model").model().clone(),
            vec![spec.clone()],
            [scope; 32],
        )
    };
    let attempt = model(&run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("go"),
            authority: auth(1),
            wall_ms: WallMs(0),
        },
    ));
    let step = run(&mut j, batch(attempt, 1));
    let root = calls(&step)[0].occ;
    let rev = j.head().unwrap().rev;
    j.commit(CommitPlan {
        session: j.head().unwrap().session,
        expected_rev: rev,
        entries: vec![Entry::ChildToolIntent {
            facts: None,
            turn: TurnId(1),
            generation: 1,
            parent: root,
            tool: "tool".into(),
            args: json!({}),
            replay: ReplayPolicy::Idempotent,
        }],
    })
    .unwrap();
    let resume = |session_id, scope| Event::Resume {
        target: ExecutionId {
            session_id,
            turn: TurnId(1),
            generation: 1,
        },
        authority: auth(scope),
        wall_ms: WallMs(2),
    };
    assert!(matches!(
        plan(&j, resume(SessionId("other".into()), 1)),
        Err(MachineError::InvalidEvent(_))
    ));
    assert_eq!(
        plan(&j, resume(sid(), 2)),
        Err(MachineError::AuthorityMismatch)
    );
    let resumed = run(&mut j, resume(sid(), 1));
    assert!(matches!(&resumed.effect, Some(Effect::CallModel { .. })));
    let records = j.all_records().unwrap();
    assert!(
        records
            .iter()
            .any(|rec| matches!(rec.entry, Entry::ChildToolObserved {
        occ, status: ToolStatus::Unknown, ..
    } if occ.seq.0 == rev.0 + 1))
    );
    assert!(
        records
            .iter()
            .any(|rec| matches!(rec.entry, Entry::ToolResult {
        occ, status: ToolStatus::Unknown, ..
    } if occ == root))
    );
}

#[test]
fn compaction_only_advances_across_settled_turns() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("one")));
    let step = run(&mut j, batch(attempt, 1));
    let call = &calls(&step)[0];
    let next = run(&mut j, observe(call, "observed", None));
    finish(&mut j, model(&next));
    let cut = j.head().unwrap().rev;
    let mut compact = |covered_through| {
        j.commit(CommitPlan::new(
            &j.head().unwrap(),
            vec![Entry::Compaction {
                covered_through,
                summary: "previous".into(),
                pinned: vec![],
                recent: vec![],
                recent_inputs: vec![],
                files: Default::default(),
                local_fallback: false,
                proof: None,
            }],
        ))
    };
    assert!(compact(call.occ.seq).is_err());
    compact(cut).unwrap();
    assert!(compact(cut).is_err());
}

#[test]
fn transcript_preserves_missing_revision_and_clears_live_on_resume() {
    let mut j = MemJournal::new(sid());
    run(&mut j, submit("go"));
    let mut view = Transcript::new();
    let records = j.all_records().unwrap();
    assert!(!view.apply(&records[1]));
    assert_eq!(view.rev(), Seq(0));
    assert!(view.apply(&records[0]));
    view.set_live(LiveTail {
        text: "stale".into(),
        ..LiveTail::default()
    });
    assert!(view.apply(&records[1]));
    assert!(view.apply(&records[0]));
    assert_eq!(view.rev(), Seq(2));
    assert_eq!(view.live(), &LiveTail::default());
}

#[test]
fn turn_resumed_preserves_committed_agent_progress_for_interruption() {
    let mut view = Transcript::new();
    let rec = |seq, entry| Record {
        seq: Seq(seq),
        entry,
    };
    let turn = TurnId(1);
    let attempt = AttemptId(1);
    assert!(view.apply(&rec(
        1,
        Entry::AgentProgress {
            turn,
            attempt,
            update: ion_session::AgentUpdate::Text("partial peer reply".into()),
        },
    )));
    assert!(view.apply(&rec(
        2,
        Entry::TurnResumed {
            turn,
            authority: auth("model"),
            generation: 1,
            wall_ms: WallMs(2),
        },
    )));
    assert_eq!(view.live(), &LiveTail::default());
    assert!(view.apply(&rec(3, Entry::AgentInterrupted { turn, attempt })));
    assert!(view.items().iter().any(|item| matches!(
        &item.kind,
        ion_session::ItemKind::Assistant(msg)
            if msg.parts.iter().any(|p| matches!(p, ion_ai::ContentPart::Text(t) if t == "partial peer reply"))
    )));
}

#[test]
fn context_envelope_counts_against_available_bytes() {
    let cfg = projection::config(256);
    let provider = route("test");
    assert!(!project_messages(&[], &provider, &cfg).needs_compaction);
    let out = project_with_envelope(&[], &provider, &cfg, 239);
    assert_eq!(out.estimated_bytes, 241);
    assert!(out.needs_compaction);
}

#[test]
fn compaction_keeps_tool_prefix_before_surviving_provider_signature() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("covered")));
    finish(&mut j, attempt);
    let cut = j.head().unwrap().rev;
    let step = run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("uncovered"),
            authority: auth("model"),
            wall_ms: WallMs(1),
        },
    );
    let a = run(
        &mut j,
        done_for(TurnId(2), model(&step), StopReason::ToolUse, vec![call()]),
    );
    let b = run(&mut j, observe(&calls(&a)[0], &"A".repeat(5000), None));
    let a = run(
        &mut j,
        done_for(TurnId(2), model(&b), StopReason::ToolUse, vec![call()]),
    );
    let b = run(&mut j, observe(&calls(&a)[0], "new", None));
    run(
        &mut j,
        done_for(TurnId(2), model(&b), StopReason::EndTurn, vec![reasoning()]),
    );
    j.commit(CommitPlan::new(
        &j.head().unwrap(),
        vec![Entry::Compaction {
            covered_through: cut,
            summary: "summary".into(),
            pinned: vec![],
            recent: vec![],
            recent_inputs: vec![],
            files: Default::default(),
            local_fallback: false,
            proof: None,
        }],
    ))
    .unwrap();
    let records = j.all_records().unwrap();
    let cfg = ContextConfig {
        keep_recent_turns: 0,
        ..projection::config(1000)
    };
    let own = project_messages(&records, &route("provider"), &cfg);
    assert_eq!(own.microcompacted, 0);
    assert!(own.needs_compaction);
    let foreign = project_messages(&records, &route("other"), &cfg);
    assert_eq!(foreign.microcompacted, 1);
    assert!(!foreign.needs_compaction);
    assert_eq!(
        estimate_request_bytes(&records, &route("other"), 0),
        serde_json::to_vec(&foreign.messages).unwrap().len()
    );
}
