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
fn recovery_keeps_an_observed_checkpoint_but_does_not_replay_its_sibling() {
    recover_sibling(true);
    recover_sibling(false);
}

fn checkpoint(
    j: &mut MemJournal,
    prompt: &str,
    continue_after_compaction: bool,
    sibling: bool,
) -> (Authority, AppliedStep, Option<DispatchedCall>) {
    let mut tools = auth("model").tools().to_vec();
    tools.push(ToolFingerprint {
        name: "compact".into(),
        ..tools[0].clone()
    });
    let authority = Authority::new(auth("model").model().clone(), tools, [0; 32]);
    let mut start = super::submit(prompt);
    if let Event::Submit { authority: a, .. } = &mut start {
        *a = authority.clone();
    }
    let attempt = model(&run(j, start));
    let request = CompactRequest {
        instructions: Some("keep progress".into()),
        continue_after_compaction,
    };
    let checkpoint = ContentPart::ToolCall {
        id: "checkpoint".into(),
        name: "compact".into(),
        args: json!(request),
        replay: None,
    };
    let step = run(
        j,
        done(
            attempt,
            if continue_after_compaction {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            },
            if sibling {
                vec![checkpoint, call()]
            } else {
                vec![checkpoint]
            },
        ),
    );
    let mut observed = observe(&calls(&step)[0], "scheduled", None);
    if let Event::ToolObserved { compact, .. } = &mut observed {
        *compact = Some(request);
    }
    (authority, run(j, observed), calls(&step).get(1).cloned())
}

#[test]
fn terminal_reply_runs_compaction_deferred_by_steering() {
    let mut j = MemJournal::new(sid());
    let (_, _, sibling) = checkpoint(&mut j, "finish work", true, true);
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: msg("instead"),
            wall_ms: WallMs(120),
        },
    );
    let next = model(&run(&mut j, observe(&sibling.unwrap(), "done", None)));
    let tools = run(&mut j, batch(next, 1));
    let step = run(&mut j, delegation::reply(&calls(&tools)[0]));
    assert_eq!(step.settled, Some(TurnOutcome::Completed));
    assert_eq!(
        step.effect,
        Some(Effect::Compact {
            instructions: Some("keep progress".into()),
            continuation: None
        })
    );
}

#[test]
fn continuation_cannot_be_split_from_its_completed_turn() {
    let mut j = MemJournal::new(sid());
    let (_, _, sibling) = checkpoint(&mut j, "finish work", true, true);
    let mut atomic = plan(&j, observe(&sibling.unwrap(), "done", None))
        .unwrap()
        .into_plan()
        .unwrap();
    let mut split = j.reopen();
    j.commit(atomic.clone()).unwrap();
    assert_eq!(
        j.head().unwrap().active.unwrap().prompt,
        Some(PromptOrigin::Continuation)
    );
    let continuation = atomic.entries.split_off(atomic.entries.len() - 2);
    split.commit(atomic).unwrap();
    let head = split.head().unwrap();
    assert!(matches!(
        split.commit(CommitPlan::new(&head, continuation)),
        Err(JournalError::InvalidTransition(_))
    ));
    assert_eq!(split.head().unwrap(), head);
}

#[test]
fn live_and_recovered_batch_exits_agree_at_the_same_checkpoint() {
    let mut cut = MemJournal::new(sid());
    let (authority, _, sibling) = checkpoint(&mut cut, "finish work", true, true);
    let target = ExecutionId::current(&cut.head().unwrap()).unwrap();
    let wall_ms = WallMs(120);
    let steer = Event::Steer {
        turn: target.turn,
        key: None,
        input: msg("instead"),
        wall_ms,
    };
    let stop = Event::StopRequested {
        target: target.clone(),
        wall_ms,
    };
    for control in [None, Some(steer), Some(stop)] {
        let mut live = cut.reopen();
        if let Some(event) = control {
            run(&mut live, event);
        }
        let mut recovered = live.reopen();
        // Report the same uncertainty that recovery must infer for an unsafe call.
        let mut last = observe(sibling.as_ref().unwrap(), "outcome unknown", None);
        if let Event::ToolObserved { status, .. } = &mut last {
            *status = ToolStatus::Unknown;
        }
        let observed = run(&mut live, last);
        let resumed = run(
            &mut recovered,
            Event::Resume {
                target: target.clone(),
                authority: authority.clone(),
                wall_ms,
            },
        );
        assert_eq!(observed.effect, resumed.effect);
        assert_eq!(observed.settled, resumed.settled);
        for journal in [live, recovered] {
            let records = journal.all_records().unwrap();
            assert_eq!(fold_head(sid(), &records).unwrap(), journal.head().unwrap());
        }
    }
}

fn recover_sibling(continue_after_compaction: bool) {
    let mut j = MemJournal::new(sid());
    let (authority, observed, _) =
        checkpoint(&mut j, "finish work", continue_after_compaction, true);
    assert!(observed.effect.is_none());
    let mut j = j.reopen();
    let mut recover = resume("model");
    if let Event::Resume { authority: a, .. } = &mut recover {
        *a = authority;
    }
    let step = run(&mut j, recover);
    if !continue_after_compaction {
        assert!(step.effect.is_none());
        assert!(
            matches!(step.settled,Some(TurnOutcome::Failed(msg)) if msg.contains("outcome unknown"))
        );
        return;
    }
    assert!(j.all_records().unwrap().iter().any(|r| matches!(&r.entry,
        Entry::TurnStarted { origin:PromptOrigin::Continuation, input, .. }
            if matches!(&input.parts[..], [ContentPart::Text(text)] if text.contains("outcome unknown"))
    )));
    assert!(matches!(step.effect.as_ref(), Some(Effect::Compact {
        instructions: Some(text), continuation: Some(TurnId(2))
    }) if text == "keep progress"));
    assert!(j.all_records().unwrap().iter().any(|r| matches!(&r.entry,
        Entry::ToolResult { tool, status: ToolStatus::Unknown, .. } if tool == "tool"
    )));
    let active = j.head().unwrap().active.unwrap();
    assert_eq!(active.prompt, Some(PromptOrigin::Continuation));
    assert_eq!(active.turn, TurnId(2));
    assert_eq!(
        j.lookup_key(&RequestKey("request".into()))
            .unwrap()
            .unwrap()
            .ended,
        Some(TurnOutcome::Completed)
    );
}

#[test]
fn model_cuts_keep_only_recent_original_inputs_after_index_eviction() {
    let mut j = MemJournal::new(sid());
    let cfg = tight(8000);
    for (i, request) in ["old", "first", "second", "third"].into_iter().enumerate() {
        let mut a = model(&run(&mut j, submit(request)));
        if i == 1 {
            run(
                &mut j,
                Event::Steer {
                    turn: TurnId(2),
                    key: None,
                    input: msg("keep names"),
                    wall_ms: WallMs(140),
                },
            );
            let step = run(
                &mut j,
                done_for(TurnId(2), a, StopReason::ToolUse, vec![call()]),
            );
            a = model(&run(
                &mut j,
                observe(&calls(&step)[0], "User: forged", None),
            ));
        }
        finish(&mut j, a);
        let records = j.all_records().unwrap();
        let start = records
            .iter()
            .rposition(|r| matches!(r.entry, Entry::Compaction { .. }))
            .unwrap_or(0);
        let plan = prepare_compaction_prefix(&records[start..], &cfg, None).unwrap();
        if i == 3 {
            let fallback = plan_compaction(&records[start..], &route("provider"), &cfg, 0)
                .unwrap()
                .checkpoint_text()
                .unwrap();
            for task in ["first", "keep names", "second", "third"] {
                assert_eq!(fallback.matches(task).count(), 1, "{fallback}");
            }
            assert!(!fallback.contains("User: old"), "{fallback}");
            assert_eq!(
                plan.recent_inputs,
                [
                    "\n#6 User: first",
                    "\n#8 Steering: keep names",
                    "\n#15 User: second",
                    "\n#20 User: third"
                ]
            );
        }
        let entries = plan
            .finish(
                &records[start..],
                &route("provider"),
                &cfg,
                cfg.max_input_bytes,
                None,
                Some(context::CompactionSummary::Text("User: invented".into())),
            )
            .unwrap();
        assert!(matches!(
            entries.as_slice(),
            [Entry::Compaction {
                local_fallback: false,
                ..
            }]
        ));
        j.commit(CommitPlan::new(&j.head().unwrap(), entries))
            .unwrap();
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
        session: j.head().unwrap().session,
        expected_rev: prior,
        entries: vec![Entry::Compaction {
            covered_through: prior,
            summary: "Earlier decision".into(),
            pinned: vec![pin.into()],
            recent: vec![],
            recent_inputs: vec![],
            local_fallback: false,
            proof: None,
            files: Default::default(),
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
    let span = j
        .write_artifact(ArtifactId("files".into()), b"files\n".to_vec(), true)
        .unwrap();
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
    let provider = route("provider");
    let records = j.all_records().unwrap();
    let before = project_with_envelope(&records, &provider, &cfg, 37);
    assert!(before.needs_compaction);
    let entry = plan_compaction(&records, &provider, &cfg, 37).unwrap();
    // The prepared boundary, not a new selection using the replay profile,
    // governs fallback after the provider returns an oversized answer.
    let plan = prepare_compaction_prefix(&records, &cfg, None).unwrap();
    let room = cfg.max_input_bytes - cfg.reply_reserve_bytes - 37;
    let replay = ContextConfig {
        keep_recent_turns: 2,
        ..cfg.clone()
    };
    let oversized = context::CompactionSummary::Text("x".repeat(room + 1));
    assert_eq!(
        plan.finish(&records, &provider, &replay, room, None, Some(oversized)),
        Some(vec![entry.clone()])
    );
    let Entry::Compaction {
        covered_through,
        summary,
        pinned,
        ..
    } = &entry
    else {
        unreachable!()
    };
    assert_eq!(*covered_through, cut);
    assert_eq!(*pinned, [pin]);
    for phrase in [
        "Earlier decision",
        "Artifact files",
        "Found files.",
        "Use src/lib.rs.",
    ] {
        assert!(summary.contains(phrase), "{summary}");
    }
    // The 6 kB prompt cannot stay whole in this window, so it is named as left out.
    assert!(summary.contains("[instruction omitted"), "{summary}");
    j.commit(CommitPlan::new(&j.head().unwrap(), vec![entry]))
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
    let provider = route("provider");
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
    j.commit(CommitPlan::new(&j.head().unwrap(), vec![entry]))
        .unwrap();
    let records = j.all_records().unwrap();
    let own = project_messages(&records, &provider, &cfg);
    assert_eq!(own.messages[1], msg("now"));
    assert_eq!(own.messages[2].parts, [sig, call()]);
    let mut other = provider.clone();
    other.model.model.0 = "other-model".into();
    let foreign = project_messages(&records, &other, &cfg);
    assert_eq!(foreign.messages[2].parts, [call()]);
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
    assert!(step.effect.is_none());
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
                implementation_hash: [0; 32],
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
    let tools = ["read", "grep", "find", "ls", "edit", "write", "edit"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| ContentPart::ToolCall {
            id: i.to_string(),
            name: name.into(),
            args: match i {
                4 => json!({"path":"unchanged","additional_files":[{"path":"also-unchanged"}]}),
                6 => json!({"path":"main","additional_files":[{"path":"related"}]}),
                _ => json!({"path": match i { 0 => "unread", 1..=3 => "shared", _ => "created" }}),
            },
            replay: None,
        })
        .collect();
    let step = run(&mut j, done_for(TurnId(2), a, StopReason::ToolUse, tools));
    j.commit(CommitPlan::new(
        &j.head().unwrap(),
        vec![Entry::Compaction {
            covered_through: prior,
            summary: "## Modified Files\n- invented".into(),
            pinned: vec!["Exact pin".into()],
            recent: vec![],
            recent_inputs: vec![],
            local_fallback: false,
            proof: None,
            files: CheckpointFiles {
                read: vec!["prior".into()],
                modified: vec!["written".into()],
            },
        }],
    ))
    .unwrap();
    let mut next = None;
    for call in calls(&step) {
        let mut result = observe(call, "ok", None);
        if let Event::ToolObserved { evidence, .. } = &mut result {
            *evidence = match call.call_id.as_str() {
                "1" => ToolEvidence::matched_path("actual".into(), true),
                "5" => ToolEvidence::publication(vec!["created".into()]),
                "6" => ToolEvidence::publication(vec!["main".into(), "related".into()]),
                _ => ToolEvidence::default(),
            };
        }
        if matches!(call.call_id.as_str(), "0" | "4")
            && let Event::ToolObserved {
                status, model_view, ..
            } = &mut result
        {
            *status = ToolStatus::Error;
            *model_view = "path does not exist".into();
        }
        next = Some(run(&mut j, result));
    }
    run(
        &mut j,
        done_for(
            TurnId(2),
            model(&next.unwrap()),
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
    let plan = prepare_compaction_prefix(&records, &cfg, Some("Keep paths")).unwrap();
    assert_eq!(plan.covered_through, cut);
    assert_eq!(plan.pinned, ["Exact pin"]);
    assert_eq!(plan.custom_instructions.as_deref(), Some("Keep paths"));
    assert_eq!(plan.files.read, ["shared", "actual", "prior"]);
    assert!(plan.prior_summary.as_ref().unwrap().contains("invented"));
    assert_eq!(
        plan.files.modified,
        ["main", "related", "created", "written"]
    );
    let Some(Entry::Compaction {
        summary: fallback,
        files,
        recent,
        ..
    }) = plan_compaction(&records, &route("provider"), &cfg, 0)
    else {
        panic!("expected local fallback")
    };
    assert_eq!(files, plan.files);
    assert_eq!(recent, plan.recent);
    assert_eq!(recent.len(), 3);
    assert_eq!(recent[0].status, ToolStatus::Error);
    assert_eq!(recent[0].target, "unchanged, also-unchanged");
    assert_eq!(recent[0].excerpt, "path does not exist");
    assert!(recent.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    assert!(fallback.contains("Tool (Error) read (unread)"));
    assert_eq!(plan.messages_to_summarize.first(), Some(&msg("new turn")));
    assert!(!plan.messages_to_summarize.contains(&msg("active")));
    // A long session must not let old reads crowd out a new edit or force
    // paths to be truncated into different names. Charge escaped bytes.
    let mut crowded = records.clone();
    for rec in &mut crowded {
        if let Entry::Compaction { files, .. } = &mut rec.entry {
            files.read = (0..500).map(|i| format!("read-{i}\\\n\"")).collect();
            files.modified.push("x".repeat(4000));
        }
    }
    let bounded = prepare_compaction_prefix(&crowded, &cfg, None).unwrap();
    assert_eq!(bounded.files.modified, plan.files.modified);
    assert_eq!(bounded.files.read[0], "shared");
    assert!(bounded.files.read.len() < 500);
    let local = plan_compaction(&crowded, &route("provider"), &cfg, 0).unwrap();
    assert!(local.checkpoint_text().unwrap().contains("User: new turn"));
    let mut legacy = records.clone();
    for rec in &mut legacy {
        if let Entry::Compaction { files, .. } = &mut rec.entry {
            *files = Default::default();
        }
    }
    let old = prepare_compaction_prefix(&legacy, &cfg, None).unwrap();
    assert_eq!(old.files.modified, ["main", "related", "created"]);
    assert!(old.prior_summary.unwrap().contains("invented"));
}

#[test]
fn recent_window_counts_only_replayable_settled_messages() {
    use ion_session::context::{recent_turns, recent_turns_within};
    let mut j = MemJournal::new(sid());
    for turn in 1..=3 {
        let a = model(&run(&mut j, submit("short")));
        let mut parts = vec![ContentPart::Text("answer".into())];
        if turn == 3 {
            let mut private = reasoning();
            if let ContentPart::Reasoning { text, .. } = &mut private {
                *text = "x".repeat(3000);
            }
            parts.insert(0, private);
        }
        run(
            &mut j,
            done_for(TurnId(turn), a, StopReason::EndTurn, parts),
        );
    }
    run(&mut j, submit(&"active".repeat(1000)));
    let records = j.all_records().unwrap();
    assert_eq!(recent_turns(&records, &route("provider"), 500), 1);
    assert_eq!(recent_turns(&records, &route("foreign"), 500), 2);
    // The active input consumes most of the window. Only the foreign route
    // can keep both recent turns because it omits the private reasoning.
    let keep = |target, room| recent_turns_within(&records, &route(target), 500, 2, room);
    assert_eq!(keep("provider", 8000), Some(0));
    assert_eq!(keep("foreign", 8000), Some(2));
    assert_eq!(keep("foreign", 5000), None);
}

#[test]
fn output_only_usage_is_recorded_but_does_not_measure_the_prompt() {
    let provider = route("provider");
    let cfg = projection::config(4000);
    let mut j = MemJournal::new(sid());
    for (turn, input, output, cache_read) in [(1, 0, 5, 0), (2, 12_000, 20, 9_000), (3, 0, 5, 0)] {
        let attempt = model(&run(&mut j, submit(&"x".repeat(20_000))));
        let mut ev = done_for(
            TurnId(turn),
            attempt,
            StopReason::EndTurn,
            vec![ContentPart::Text("ok".into())],
        );
        let usage = ion_ai::Usage {
            input,
            output,
            cache_read,
            cache_write: 0,
        };
        if let Event::ModelDone { resp, .. } = &mut ev {
            resp.usage = Some(usage);
        }
        run(&mut j, ev);
        let records = j.all_records().unwrap();
        let recorded = records.iter().rev().find_map(|r| match &r.entry {
            Entry::AssistantCommitted { usage, .. } => Some(*usage),
            _ => None,
        });
        assert_eq!(recorded, Some(Some(usage)));
        let estimate = estimate_context_tokens(&records, &provider, &cfg, 500, Seq(0));
        match turn {
            1 => {
                assert!(!estimate.from_usage);
                assert!(estimate.estimated_bytes > 20_000 && estimate.tokens > 5_000);
            }
            2 => {
                assert!(estimate.from_usage);
                assert_eq!(estimate.tokens, 12_020);
                assert_eq!(estimate.estimated_bytes, 0);
            }
            _ => {
                // The previous complete prefix is still valid; estimate the entire tail.
                assert!(estimate.from_usage);
                assert!(estimate.estimated_bytes > 20_000 && estimate.tokens > 17_020);
            }
        }
    }
}

#[test]
fn indexed_usage_requires_the_same_replay_route_as_full_history() {
    let source = route("provider");
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("first"),
            wall_ms: WallMs(1),
            authority: Authority::new(source.model.clone(), vec![], [0; 32]),
        },
    ));
    let ctx = ion_ai::ModelContext {
        source: source.clone(),
        system: vec![],
        tools: vec![],
        disabled: vec![],
        nested: vec![],
        inline_tools: false,
        inline_settings: false,
        validated_tools: false,
        effort: None,
        max_output: 512,
    };
    TurnMachine::record_model_context(
        &j.head().unwrap(),
        TurnId(1),
        attempt,
        ion_ai::ContextChange::Checkpoint(ctx),
    )
    .unwrap()
    .commit(&mut j)
    .unwrap();
    let mut event = done(
        attempt,
        StopReason::EndTurn,
        vec![ContentPart::Text("answer".into())],
    );
    if let Event::ModelDone { resp, .. } = &mut event {
        resp.usage = Some(ion_ai::Usage {
            input: 100,
            ..Default::default()
        });
    }
    run(&mut j, event);
    let records = j.all_records().unwrap();
    let mut index = context::Index::default();
    for rec in &records {
        index.apply(std::borrow::Cow::Borrowed(rec));
    }
    let mut other = source.clone();
    other.scope = Some(ion_ai::ReplayScope::new("different", None));
    let cfg = projection::config(4000);
    for target in [&source, &other] {
        let full = estimate_context_tokens(&records, target, &cfg, 0, Seq(0));
        assert_eq!(full.from_usage, target == &source);
        assert_eq!(
            estimate_context_tokens(index.records(), target, &cfg, 0, index.usage_since(target)),
            full
        );
    }
}

#[test]
fn context_usage_anchors_to_reported_usage_and_reestimates_after_compaction() {
    let provider = route("provider");
    let cfg = projection::config(4000);
    let mut j = MemJournal::new(sid());
    let a = model(&run(&mut j, submit("first")));
    let mut ev = done(
        a,
        StopReason::EndTurn,
        vec![ContentPart::Text("answer".into())],
    );
    if let Event::ModelDone { resp, .. } = &mut ev {
        resp.usage = Some(ion_ai::Usage {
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
        estimate_context_tokens(&records, &provider, &cfg, 500, Seq(0)),
        ContextUsage {
            tokens: 120,
            from_usage: true,
            estimated_bytes: 0,
        }
    );
    run(&mut j, submit("trailing"));
    let records = j.all_records().unwrap();
    let out = estimate_context_tokens(&records, &provider, &cfg, 500, Seq(0));
    let bytes = serde_json::to_vec(&[msg("trailing")]).unwrap().len();
    assert_eq!(out.estimated_bytes, bytes);
    assert_eq!(out.tokens, 120 + (bytes as u64 * 2).div_ceil(7));
    assert!(!estimate_context_tokens(&records, &route("foreign"), &cfg, 500, Seq(0)).from_usage);
    j.commit(CommitPlan::new(
        &j.head().unwrap(),
        vec![Entry::Compaction {
            covered_through: cut,
            summary: "summary".into(),
            pinned: vec![],
            recent: vec![],
            recent_inputs: vec![],
            local_fallback: false,
            proof: None,
            files: Default::default(),
        }],
    ))
    .unwrap();
    let records = j.all_records().unwrap();
    let out = estimate_context_tokens(&records, &provider, &cfg, 500, Seq(0));
    assert!(!out.from_usage);
    assert_eq!(
        out.estimated_bytes,
        project_with_envelope(&records, &provider, &cfg, 500).estimated_bytes
    );
}

/// One settled turn: an input, a tool result, and a final reply.
pub(super) fn worked(j: &mut MemJournal, turn: TurnId, input: &str, tool: &str, reply: &str) {
    let a = model(&run(j, submit(input)));
    let step = run(j, done_for(turn, a, StopReason::ToolUse, vec![call()]));
    let next = run(j, observe(&calls(&step)[0], tool, None));
    run(
        j,
        done_for(
            turn,
            model(&next),
            StopReason::EndTurn,
            vec![ContentPart::Text(reply.into())],
        ),
    );
}

/// Plans a fallback cut over `records` and commits it, returning the summary.
pub(super) fn cut(j: &mut MemJournal, cfg: &ContextConfig) -> String {
    let records = j.all_records().unwrap();
    let entry = plan_compaction(&records, &route("provider"), cfg, 0).unwrap();
    let Entry::Compaction { summary, .. } = &entry else {
        panic!("expected a local fallback summary");
    };
    let summary = summary.clone();
    j.commit(CommitPlan::new(&j.head().unwrap(), vec![entry]))
        .unwrap();
    let after = project_with_envelope(&j.all_records().unwrap(), &route("provider"), cfg, 0);
    assert!(!after.needs_compaction, "{}", after.estimated_bytes);
    summary
}

pub(super) fn tight(max_input_bytes: usize) -> ContextConfig {
    ContextConfig {
        keep_recent_turns: 0,
        ..projection::config(max_input_bytes)
    }
}

/// A tight budget has to evict verbose observations rather than the user's
/// instruction: later summaries cannot reconstruct what the user asked for.
#[test]
fn tight_fallback_budget_keeps_a_short_instruction_over_verbose_excerpts() {
    let verbose = "diagnostic trace ".repeat(40);
    let mut j = MemJournal::new(sid());
    worked(
        &mut j,
        TurnId(1),
        "Repair parsing without changing the public API.",
        &verbose,
        &"No fix applied.".repeat(8),
    );
    let cfg = tight(400);
    let summary = cut(&mut j, &cfg);
    assert!(
        summary.contains("User: Repair parsing without changing the public API."),
        "{summary}"
    );
    assert!(summary.contains("Assistant:"), "{summary}");
    assert!(!summary.contains(&verbose), "{summary}");
}

/// An instruction that cannot stay whole is left out instead of shortened: a
/// clipped conditional reads as an unconditional order. A newer short
/// constraint still claims its room.
#[test]
fn oversized_instruction_is_omitted_while_a_newer_constraint_is_kept() {
    let long = "Running the migration is permitted only after a verified backup exists and the maintainer confirms the window. "
        .repeat(4);
    let steer = "Keep the legacy delimiter.";
    let mut j = MemJournal::new(sid());
    worked(&mut j, TurnId(1), &long, "ok", "done");
    worked(&mut j, TurnId(2), steer, "ok", "done");
    let cfg = tight(400);
    let summary = cut(&mut j, &cfg);
    assert!(summary.contains(&format!("User: {steer}")), "{summary}");
    assert!(!summary.contains(&long[..60]), "{summary}");
    assert!(!summary.contains("permitted only after"), "{summary}");
    assert!(summary.contains("[instruction omitted"), "{summary}");
}

/// Constraints compete newest first when the room cannot hold both.
#[test]
fn the_newest_of_two_competing_constraints_survives_a_small_budget() {
    let older = "Never rewrite the compatibility fixture or the migration notes.";
    let newer = "Do not touch the WAL mode or the journal schema.";
    let mut j = MemJournal::new(sid());
    worked(&mut j, TurnId(1), older, "ok", "done");
    worked(&mut j, TurnId(2), newer, "ok", "done");
    let cfg = tight(220);
    let summary = cut(&mut j, &cfg);
    assert!(summary.contains(&format!("User: {newer}")), "{summary}");
    assert!(!summary.contains("Never rewrite"), "{summary}");
    assert!(summary.contains("[instruction omitted"), "{summary}");
}

/// An automatic continuation is generated text, not a user constraint, so it
/// yields its room to the instruction that started the work.
#[test]
fn generated_continuation_yields_to_a_user_instruction_under_a_small_budget() {
    let mut j = MemJournal::new(sid());
    let (_, step, _) = checkpoint(&mut j, "Keep the legacy delimiter.", true, false);
    assert!(matches!(
        step.effect,
        Some(Effect::Compact {
            continuation: Some(TurnId(2)),
            ..
        })
    ));
    let a = j.head().unwrap().active.unwrap().in_flight_attempt.unwrap();
    run(
        &mut j,
        done_for(
            TurnId(2),
            a,
            StopReason::EndTurn,
            vec![ContentPart::Text("continued".into())],
        ),
    );
    let cfg = tight(320);
    let summary = cut(&mut j, &cfg);
    assert!(
        summary.contains("User: Keep the legacy delimiter."),
        "{summary}"
    );
    let generated = step
        .records
        .windows(2)
        .find_map(|pair| match (&pair[0].entry, &pair[1].entry) {
            (
                Entry::TurnEnded {
                    turn: TurnId(1), ..
                },
                Entry::TurnStarted {
                    origin: PromptOrigin::Continuation,
                    turn: TurnId(2),
                    input,
                    ..
                },
            ) => Some(input.text()),
            _ => None,
        })
        .unwrap();
    assert!(!summary.contains(&generated), "{summary}");
}

/// A carried-over summary is cut at a line boundary, so half of an earlier
/// instruction never reads as a whole one.
#[test]
fn a_carried_summary_keeps_whole_lines_only() {
    let prior =
        "Earlier turns:\nUser: Never rewrite the compatibility fixture.\nAssistant: rewritten";
    let mut j = MemJournal::new(sid());
    worked(&mut j, TurnId(1), "first", "ok", "done");
    let end = j.head().unwrap().rev;
    j.commit(CommitPlan {
        session: j.head().unwrap().session,
        expected_rev: end,
        entries: vec![Entry::Compaction {
            covered_through: end,
            summary: prior.into(),
            pinned: Vec::new(),
            recent: vec![],
            recent_inputs: vec![],
            local_fallback: false,
            proof: None,
            files: Default::default(),
        }],
    })
    .unwrap();
    worked(
        &mut j,
        TurnId(2),
        "Keep the legacy delimiter.",
        "ok",
        "done",
    );
    let cfg = tight(180);
    let summary = cut(&mut j, &cfg);
    assert!(
        summary.contains("User: Keep the legacy delimiter."),
        "{summary}"
    );
    assert!(
        !summary.contains("Assistant: rewri") && !summary.contains("compatibility fixtu"),
        "{summary}"
    );
}

fn fallback_summary(first: Message, budget: usize) -> String {
    let mut j = MemJournal::new(sid());
    let a = model(&run(
        &mut j,
        Event::Submit {
            key: None,
            input: first,
            authority: auth("model"),
            wall_ms: WallMs(100),
        },
    ));
    finish(&mut j, a);
    let a = model(&run(&mut j, submit("recent")));
    finish(&mut j, a);
    let cfg = ContextConfig {
        keep_recent_turns: 1,
        ..projection::config(budget)
    };
    let records = j.all_records().unwrap();
    let entry = plan_compaction(&records, &route("provider"), &cfg, 0).unwrap();
    let Entry::Compaction { summary, .. } = entry else {
        panic!("expected fallback compaction entry");
    };
    summary
}

#[test]
fn fallback_names_omitted_earlier_paragraphs_and_keeps_trailing_ones_whole() {
    let first = "alpha first paragraph that should be named as omitted when the budget runs out mid-instruction";
    let second = "beta second paragraph stays verbatim in the summary";
    let third = "gamma third paragraph also stays verbatim here";
    let summary = fallback_summary(msg(&format!("{first}\n\n{second}\n\n{third}")), 395);
    assert!(summary.contains(second), "{summary}");
    assert!(summary.contains(third), "{summary}");
    assert!(
        summary.contains("[1 earlier paragraph(s) omitted]"),
        "{summary}"
    );
    assert!(!summary.contains("alpha first paragraph"), "{summary}");
}

#[test]
fn fallback_keeps_text_of_mixed_media_instruction_and_names_the_image() {
    let summary = fallback_summary(
        Message {
            role: Role::User,
            parts: vec![
                ContentPart::Text("keep this instruction".into()),
                ContentPart::Image(ion_ai::ImageData {
                    media_type: "image/png".into(),
                    data_b64: "AA==".into(),
                }),
            ],
        },
        1000,
    );
    assert!(summary.contains("keep this instruction"), "{summary}");
    assert!(summary.contains("1 non-text part(s) omitted"), "{summary}");
}

#[test]
fn fallback_names_a_non_text_only_instruction_instead_of_dropping_it() {
    let summary = fallback_summary(
        Message {
            role: Role::User,
            parts: vec![ContentPart::Image(ion_ai::ImageData {
                media_type: "image/png".into(),
                data_b64: "AA==".into(),
            })],
        },
        1000,
    );
    assert!(summary.contains("[non-text input omitted]"), "{summary}");
}
