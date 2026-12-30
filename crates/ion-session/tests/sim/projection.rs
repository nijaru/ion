use super::*;

pub(super) fn config(max_input_bytes: usize) -> ContextConfig {
    ContextConfig {
        max_input_bytes,
        reply_reserve_bytes: 16,
        keep_recent_turns: 1,
    }
}

#[cfg(feature = "sqlite")]
#[test]
fn historical_calls_reopen_without_facts_and_keep_their_original_projections() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.db");
    let mut journal = SqliteJournal::open_new(&db, sid()).unwrap();
    let proposals = [
        (
            "edit",
            json!({"path":"a", "additional_files":[{"path":"b"}]}),
        ),
        ("grep", json!({"pattern":"needle", "path":"src"})),
        ("bash", json!({"command_id":"job", "stdin":"private input"})),
        ("subagent", json!({"label":"review"})),
    ];
    let authority = Authority::new(
        auth("model").model().clone(),
        proposals
            .iter()
            .map(|(name, _)| ToolFingerprint {
                name: (*name).into(),
                schema_hash: [0; 32],
                implementation_hash: [0; 32],
                replay: ReplayPolicy::Unsafe,
            })
            .collect(),
        [0; 32],
    );
    let start = run(
        &mut journal,
        Event::Submit {
            key: None,
            input: msg("start"),
            authority,
            wall_ms: WallMs(1),
        },
    );
    let parts = proposals
        .into_iter()
        .map(|(tool, args)| ContentPart::ToolCall {
            id: tool.into(),
            name: tool.into(),
            args,
            replay: None,
        })
        .collect();
    let batch = run(
        &mut journal,
        done(model(&start), StopReason::ToolUse, parts),
    );
    let raw = r#"{"text":"findings","outcome":"completed"}"#;
    let mut last = None;
    for call in calls(&batch).iter().rev() {
        last = Some(run(&mut journal, observe(call, raw, None)));
    }
    finish(&mut journal, model(&last.unwrap()));
    let original = journal.all_records().unwrap();
    let bytes = serde_json::to_string(&original).unwrap();
    assert!(!bytes.contains("\"facts\""));
    drop(journal);
    let records = SqliteJournal::open_existing(&db)
        .unwrap()
        .all_records()
        .unwrap();
    assert_eq!(serde_json::to_string(&records).unwrap(), bytes);
    let mut transcript = Transcript::new();
    for record in &records {
        assert!(transcript.apply(record));
    }
    let rows: Vec<_> = transcript
        .items()
        .iter()
        .filter_map(|row| match &row.kind {
            ItemKind::Tool {
                target, preview, ..
            } => Some((target.as_deref().unwrap(), preview.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("review", "findings\ncompleted"),
            ("send input job", raw),
            ("needle in src", raw),
            ("2 files: a, b", raw)
        ]
    );
    let plan = prepare_compaction_prefix(&records, &super::compaction::tight(32768), None).unwrap();
    assert_eq!(plan.files.read, ["src"]);
    assert_eq!(
        plan.recent
            .iter()
            .map(|n| n.target.as_str())
            .collect::<Vec<_>>(),
        ["job", "a"]
    );
}

#[test]
fn search_targets_distinguish_patterns_and_explicit_roots() {
    use ion_session::transcript::tool_target;
    use serde_json::json;

    for (tool, args, target) in [
        ("grep", json!({"pattern":"TODO|FIXME"}), "TODO|FIXME"),
        (
            "grep",
            json!({"pattern":"pub fn prompt","path":"crates"}),
            "pub fn prompt in crates",
        ),
        (
            "find",
            json!({"pattern":"docs/*.md","path":"."}),
            "docs/*.md",
        ),
    ] {
        assert_eq!(tool_target(tool, &args, None).as_deref(), Some(target));
    }
}

#[test]
fn edit_targets_show_the_scope_before_paths_are_clipped() {
    use ion_session::transcript::tool_target;
    use serde_json::json;

    let cwd = Some(std::path::Path::new("repo"));
    let mut args = json!({"path":"repo/jobs.py", "additional_files":[]});
    assert_eq!(tool_target("edit", &args, cwd).as_deref(), Some("jobs.py"));
    args["additional_files"] = json!([{"path":"repo/report.py"}]);
    assert_eq!(
        tool_target("edit", &args, cwd).as_deref(),
        Some("2 files: jobs.py, report.py")
    );
    args["path"] = json!("界".repeat(500));
    let target = tool_target("edit", &args, cwd).unwrap();
    assert!(target.starts_with("2 files: ") && target.ends_with("report.py"));
    assert!(target.chars().count() <= 161);
}

#[test]
fn multiline_bash_targets_show_the_command_after_setup_on_one_row() {
    use ion_session::transcript::tool_target;

    let target =
        |command: &str| tool_target("bash", &serde_json::json!({"command":command}), None).unwrap();
    let short = target("set -e\r\ncargo test\n");
    assert!(
        short.starts_with("set -e") && short.ends_with("cargo test"),
        "{short}"
    );
    assert!(!short.contains(['\r', '\n']));
    let long = target(&format!("cd project\n# {}\ncargo check", "界".repeat(500)));
    assert!(
        long.starts_with("cd project") && long.ends_with("cargo check"),
        "{long}"
    );
    assert!(long.contains('…') && long.chars().count() <= 161);
    assert!(!long.contains(['\r', '\n']));
}

#[test]
fn allowance_reserves_capacity_for_later_slots() {
    assert_eq!(batch_allowance(10, 3, 9), 3);
    assert_eq!(batch_allowance(30, 3, 5), 5);
    assert_eq!(batch_allowance(3, 0, 9), 0);
    assert_eq!(batch_allowance(2, 3, 9), 0);
}

fn context(j: &mut impl Journal, span: ArtifactRef) {
    let old = model(&run(j, submit("old")));
    let old_call = run(j, batch(old, 1));
    let next = run(
        j,
        observe(&calls(&old_call)[0], &"A".repeat(10_000), Some(span)),
    );
    let step = run(
        j,
        done(
            model(&next),
            StopReason::EndTurn,
            vec![reasoning(), ContentPart::Text("answer".into())],
        ),
    );
    assert_eq!(step.settled, Some(TurnOutcome::Completed));
    let cut = j.head().unwrap().rev;
    let new = run(
        j,
        Event::Submit {
            key: None,
            input: msg("new"),
            authority: auth("model"),
            wall_ms: WallMs(121),
        },
    );
    let call = run(
        j,
        done_for(TurnId(2), model(&new), StopReason::ToolUse, vec![call()]),
    );
    let next = run(j, observe(&calls(&call)[0], &"B".repeat(2_000), None));
    finish(j, model(&next));
    run(
        j,
        Event::Submit {
            key: None,
            input: msg("  active\n"),
            authority: auth("model"),
            wall_ms: WallMs(80),
        },
    );

    let assert_size = |records: &[Record]| {
        for provider in [route("foreign"), route("provider")] {
            let out = project_with_envelope(records, &provider, &config(1_000), 17);
            let want = 17 + serde_json::to_vec(&out.messages).unwrap().len();
            assert_eq!(out.estimated_bytes, want);
            assert_eq!(estimate_request_bytes(records, &provider, 17), want);
        }
    };
    assert_size(&[]);
    let cfg = config(1_000);
    let records = j.all_records().unwrap();
    assert_size(&records);
    assert_eq!(
        select_compaction_cut(&records, cfg.keep_recent_turns),
        Some(cut)
    );
    let out = project_messages(&records, &route("foreign"), &cfg);
    assert!(out.needs_compaction);
    assert_eq!(out.microcompacted, 0);
    assert_eq!(
        out.estimated_bytes,
        serde_json::to_vec(&out.messages).unwrap().len()
    );
    let view: Vec<_> = out
        .messages
        .iter()
        .flat_map(|msg| &msg.parts)
        .filter_map(|part| match part {
            ContentPart::ToolResult { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(view, [&"A".repeat(10_000), &"B".repeat(2_000)]);
    assert!(
        out.messages
            .iter()
            .flat_map(|msg| &msg.parts)
            .all(|part| !matches!(part, ContentPart::Reasoning { .. }))
    );
    let own = project_messages(&records, &route("provider"), &cfg);
    assert!(
        own.messages
            .iter()
            .flat_map(|msg| &msg.parts)
            .any(|part| *part == reasoning())
    );
    assert_eq!(out.messages.last(), Some(&msg("  active\n")));

    j.commit(CommitPlan::new(
        &j.head().unwrap(),
        vec![Entry::Compaction {
            covered_through: cut,
            summary: "prior work".into(),
            pinned: vec!["keep me".into()],
            recent: vec![],
            recent_inputs: vec![],
            local_fallback: false,
            proof: None,
            files: Default::default(),
        }],
    ))
    .unwrap();
    let records = j.all_records().unwrap();
    assert_size(&records);
    let out = project_messages(&records, &route("provider"), &config(5_000));
    assert_eq!(
        out.messages[0],
        Message {
            role: Role::User,
            parts: vec![
                ContentPart::Text("Summary of earlier conversation:\nprior work".into()),
                ContentPart::Text("keep me".into())
            ],
        }
    );
    assert_eq!(out.pinned, ["keep me"]);
    assert!(!out.needs_compaction);
    assert_eq!(out.microcompacted, 0);
    assert_eq!(select_compaction_cut(&records, 1), None);
    assert!(matches!(
        records
            .iter()
            .find(|rec| rec.seq == select_compaction_cut(&records, 0).unwrap())
            .unwrap()
            .entry,
        Entry::TurnEnded {
            turn: TurnId(2),
            ..
        }
    ));
}

#[test]
fn memory_context() {
    let mut j = MemJournal::new(sid());
    let artifact = j
        .write_artifact(ArtifactId("retained".into()), vec![b'A'; 10_000], true)
        .unwrap();
    context(&mut j, artifact);
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_context() {
    let mut j = SqliteJournal::in_memory(sid()).unwrap();
    let artifact = j
        .write_artifact(ArtifactId("retained".into()), &[b'A'; 10_000], true)
        .unwrap();
    context(&mut j, artifact);
}

#[cfg(feature = "sqlite")]
#[test]
fn legacy_reasoning_survives_reopen_but_does_not_project() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut j = SqliteJournal::open_new(&path, sid()).unwrap();
    let attempt = model(&run(&mut j, submit("start")));
    let legacy: ContentPart = serde_json::from_value(json!({"Reasoning": {
        "text":"private", "sig":{"provider":"provider","payload":"legacy signature"}
    }}))
    .unwrap();
    let next = run(
        &mut j,
        done(attempt, StopReason::ToolUse, vec![legacy, call()]),
    );
    let end = run(&mut j, observe(&calls(&next)[0], "tool result", None));
    finish(&mut j, model(&end));
    let before = j.all_records().unwrap();
    drop(j);
    let j = SqliteJournal::open_existing(&path).unwrap();
    assert_eq!(j.all_records().unwrap(), before);
    assert!(
        serde_json::to_string(&before)
            .unwrap()
            .contains("legacy signature")
    );

    let out = project_messages(&before, &route("provider"), &config(4000));
    assert_eq!(out.messages[1].parts, [call()]);
    assert!(
        matches!(&out.messages[2].parts[..], [ContentPart::ToolResult { text, .. }] if text == "tool result")
    );
    assert_eq!(j.all_records().unwrap(), before);
}

#[test]
fn peer_previews_stop_independently_at_the_first_truncated_character() {
    use ion_session::AgentUpdate::{Reasoning, Text};
    let prefix = "a".repeat(50 * 1024 - 1);
    let mut live = std::sync::Arc::new(LiveTail::default());
    for update in [
        Text(format!("{prefix}界")),
        Text("x".into()),
        Reasoning(prefix.clone()),
        Reasoning("é".into()),
        Reasoning("y".into()),
    ] {
        LiveTail::agent_update(&mut live, &update);
    }
    assert!(live.preview_limited());
    assert_eq!(live.text, prefix);
    assert_eq!(live.reasoning, prefix);
}

#[test]
fn transcript_clears_live_tail_at_committed_boundaries() {
    let mut j = MemJournal::new(sid());
    let mut transcript = Transcript::new();
    let attempt = model(&run(&mut j, submit("start")));
    let step = run(&mut j, batch(attempt, 1));
    let live = LiveTail {
        retry: None,
        text_limited: true,
        reasoning_limited: false,
        text: "preview".into(),
        reasoning: "draft".into(),
        active_tools: vec![ion_session::ActiveTool::new("tool")],
    };
    transcript.set_live(live.clone());
    for rec in j.all_records().unwrap() {
        transcript.apply(&rec);
    }
    assert_eq!(transcript.live(), &LiveTail::default());
    assert!(matches!(transcript.items()[0].kind, ItemKind::User(_)));
    assert_eq!(transcript.items()[1].id.seq, calls(&step)[0].occ.seq);
    assert!(matches!(transcript.items()[1].kind, ItemKind::Assistant(_)));

    let target = ion_session::ExecutionId::current(&j.head().unwrap()).unwrap();
    let stop = run(
        &mut j,
        Event::StopRequested {
            target,
            wall_ms: WallMs(110),
        },
    );
    assert!(stop.settled.is_none());
    run(&mut j, observe(&calls(&step)[0], "cancelled", None));
    transcript.set_live(live);
    for rec in j.all_records().unwrap() {
        transcript.apply(&rec);
    }
    assert_eq!(transcript.live(), &LiveTail::default());
    assert_eq!(transcript.rev(), j.head().unwrap().rev);
    assert_eq!(
        transcript
            .items()
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::Tool { .. }))
            .count(),
        1
    );
}

#[test]
fn accepted_steering_precedes_the_turn_outcome() {
    for stop in [true, false] {
        let mut j = MemJournal::new(sid());
        let attempt = model(&run(&mut j, submit("start")));
        for input in ["first", "second"] {
            run(
                &mut j,
                Event::Steer {
                    turn: TurnId(1),
                    key: None,
                    input: msg(input),
                    wall_ms: WallMs(101),
                },
            );
        }
        if stop {
            let target = ion_session::ExecutionId::current(&j.head().unwrap()).unwrap();
            run(
                &mut j,
                Event::StopRequested {
                    target,
                    wall_ms: WallMs(102),
                },
            );
            run(&mut j, done(attempt, StopReason::EndTurn, vec![]));
        } else {
            run(
                &mut j,
                Event::ModelFailed {
                    turn: TurnId(1),
                    attempt,
                    err: ion_ai::WireError::Transport("offline".into()),
                    wall_ms: WallMs(102),
                },
            );
        }
        let mut transcript = Transcript::new();
        for rec in j.all_records().unwrap() {
            assert!(transcript.apply(&rec));
        }
        let items = transcript.items();
        assert!(items.windows(2).all(|pair| pair[0].id < pair[1].id));
        let [_, first, second, end] = items else {
            panic!("{items:?}")
        };
        assert!(matches!(&first.kind, ItemKind::Steer(m) if m == &msg("first")));
        assert!(matches!(&second.kind, ItemKind::Steer(m) if m == &msg("second")));
        assert!(matches!(end.kind, ItemKind::Notice(_)));
    }
}

#[test]
fn steer_during_model_keeps_turn_open_without_a_tool_batch() {
    let mut j = MemJournal::new(sid());
    let first = model(&run(&mut j, submit("start")));
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: msg("follow this"),
            wall_ms: WallMs(101),
        },
    );
    let step = run(
        &mut j,
        done(
            first,
            StopReason::EndTurn,
            vec![ContentPart::Text("working".into())],
        ),
    );
    assert!(step.settled.is_none());
    let second = model(&step);
    assert_eq!(
        j.head().unwrap().active.unwrap().in_flight_attempt,
        Some(second)
    );
    finish(&mut j, second);
}

#[test]
fn active_older_tool_result_is_protected_from_microcompaction() {
    let mut j = MemJournal::new(sid());
    let first = model(&run(&mut j, submit("start")));
    let a = run(&mut j, batch(first, 1));
    let next = run(&mut j, observe(&calls(&a)[0], &"A".repeat(5_000), None));
    run(&mut j, batch(model(&next), 1));
    let records = j.all_records().unwrap();
    let out = project_messages(&records, &route("provider"), &config(1_000));
    assert!(out.needs_compaction);
    assert_eq!(out.microcompacted, 0);
    assert_eq!(select_compaction_cut(&records, 0), None);
}

#[test]
fn split_requires_every_sibling_and_replays_the_same_checkpoint_after_recovery() {
    let mut j = MemJournal::new(sid());
    let first = model(&run(&mut j, submit("never deploy")));
    let step = run(
        &mut j,
        done(
            first,
            StopReason::ToolUse,
            vec![
                ContentPart::Text("progress ".repeat(1000)),
                call(),
                named_call(1),
            ],
        ),
    );
    run(&mut j, observe(&calls(&step)[1], "second", None));
    let steer = msg("keep this constraint");
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: steer.clone(),
            wall_ms: WallMs(115),
        },
    );
    let cfg = config(2000);
    let target = route("provider");
    assert!(project_pruned(&j.all_records().unwrap(), first, &target, &cfg, 0).is_none());
    let next = run(&mut j, observe(&calls(&step)[0], "first", None));
    let tail = run(&mut j, batch(model(&next), 1));
    let attempt = model(&run(&mut j, observe(&calls(&tail)[0], "latest", None)));
    let records = j.all_records().unwrap();
    let (entry, view) = project_pruned(&records, attempt, &target, &cfg, 0).unwrap();
    assert!(!view.needs_compaction);
    assert_eq!(view.messages[0], msg("never deploy"));
    assert_eq!(view.messages[2], steer);
    assert_eq!(view.messages[3].parts, [call()]);
    assert_eq!(view.messages.len(), 5);
    let mut missing = records.clone();
    missing.retain(
        |r| !matches!(r.entry, Entry::ToolResult { occ, .. } if occ == calls(&step)[0].occ),
    );
    assert!(project_pruned(&missing, attempt, &target, &cfg, 0).is_none());
    let mut unknown = records.clone();
    for r in &mut unknown {
        if let Entry::ToolResult { occ, status, .. } = &mut r.entry
            && *occ == calls(&step)[1].occ
        {
            *status = ToolStatus::Unknown;
        }
    }
    assert!(project_pruned(&unknown, attempt, &target, &cfg, 0).is_none());
    let mut signed = records;
    for r in &mut signed {
        if let Entry::AssistantCommitted { msg, .. } = &mut r.entry {
            msg.parts.push(reasoning());
            break;
        }
    }
    assert!(project_pruned(&signed, attempt, &target, &cfg, 0).is_none());
    j.commit(CommitPlan::new(&j.head().unwrap(), vec![entry]))
        .unwrap();
    let mut j = j.reopen();
    let resumed = run(&mut j, resume("model"));
    model(&resumed);
    assert_eq!(
        project_messages(&j.all_records().unwrap(), &target, &cfg),
        view
    );
}

#[test]
fn a_settled_checkpoint_revisits_the_evidence_behind_an_active_split() {
    let mut j = MemJournal::new(sid());
    let a = model(&run(&mut j, submit("Check the generated file")));
    let large = ContentPart::ToolCall {
        id: "generate".into(),
        name: "tool".into(),
        args: json!({"path":"src/generated.rs", "content":"source body".repeat(10_000)}),
        replay: None,
    };
    let first = run(&mut j, done(a, StopReason::ToolUse, vec![large.clone()]));
    let output = format!("generating\n{}\nfailed: no space left", "🦀".repeat(4_000));
    let next = run(&mut j, observe(&calls(&first)[0], &output, None));
    let second = run(&mut j, batch(model(&next), 1));
    let attempt = model(&run(&mut j, observe(&calls(&second)[0], "checked", None)));
    let target = route("provider");
    let mut cfg = config(8_192);
    cfg.keep_recent_turns = 0;
    let records = j.all_records().unwrap();
    assert_eq!(
        project_messages(&records, &target, &cfg).messages[1].parts,
        [large]
    );
    let (cut, frozen) = project_pruned(&records, attempt, &target, &cfg, 0).unwrap();
    j.commit(CommitPlan::new(&j.head().unwrap(), vec![cut]))
        .unwrap();
    finish(&mut j, attempt);
    let records = j.reopen().all_records().unwrap();
    let plan = prepare_compaction_prefix(&records, &cfg, None).unwrap();
    let transcript = &plan.messages_to_summarize;
    assert!(serde_json::to_vec(transcript).unwrap().len() < 4_096);
    let [
        ContentPart::ToolCall {
            id,
            args,
            replay: None,
            ..
        },
    ] = &transcript[1].parts[..]
    else {
        panic!("missing original call")
    };
    assert_eq!(args["target"], "src/generated.rs");
    assert!(args["omitted_argument_bytes"].as_u64().unwrap() > 100_000);
    assert!(
        matches!(&transcript[2].parts[..], [ContentPart::ToolResult { call_id, text, .. }]
        if call_id == id && text.starts_with("generating") && text.ends_with("failed: no space left") && text.len() <= 2000)
    );
    assert!(
        project_messages(&records, &target, &cfg)
            .messages
            .starts_with(&frozen.messages)
    );
}

#[test]
fn legacy_prune_preserves_the_excerpt_prefix_of_a_signed_reply() {
    let mut j = MemJournal::new(sid());
    let first = model(&run(&mut j, submit("start")));
    let a = run(
        &mut j,
        done(
            first,
            StopReason::ToolUse,
            vec![ContentPart::Text("work".repeat(500)), call()],
        ),
    );
    let next = run(&mut j, observe(&calls(&a)[0], &"x".repeat(8000), None));
    let b = run(&mut j, batch(model(&next), 1));
    let attempt = model(&run(&mut j, observe(&calls(&b)[0], "latest", None)));
    let row = json!({"kind":"context_pruned", "turn":TurnId(1), "attempt":attempt, "keep_from":calls(&b)[0].occ.seq});
    let entry: Entry = serde_json::from_value(row.clone()).unwrap();
    assert_eq!(serde_json::to_value(&entry).unwrap(), row);
    let target = route("provider");
    let cfg = config(20000);
    let mut prefix = project_messages(&j.all_records().unwrap(), &target, &cfg).messages;
    let ContentPart::ToolResult { text, .. } = &mut prefix[2].parts[0] else {
        panic!()
    };
    *text = format!("[Tool output omitted]\n{}", "x".repeat(160));
    j.commit(CommitPlan::new(&j.head().unwrap(), vec![entry]))
        .unwrap();
    run(
        &mut j,
        done(
            attempt,
            StopReason::EndTurn,
            vec![reasoning(), ContentPart::Text("done".into())],
        ),
    );
    let view = project_messages(&j.reopen().all_records().unwrap(), &target, &cfg);
    assert_eq!(view.messages[..prefix.len()], prefix);
    assert_eq!(view.messages[prefix.len()].parts[0], reasoning());
}

#[test]
fn split_keeps_steering_between_the_batches_it_separates() {
    let mut j = MemJournal::new(sid());
    let mut attempt = model(&run(&mut j, submit("start")));
    let steer = msg("Change destination to B");
    for label in ["destination A", "destination B"] {
        let step = run(
            &mut j,
            done(
                attempt,
                StopReason::ToolUse,
                vec![ContentPart::Text(label.repeat(100)), call()],
            ),
        );
        if label == "destination A" {
            run(
                &mut j,
                Event::Steer {
                    turn: TurnId(1),
                    key: None,
                    input: steer.clone(),
                    wall_ms: WallMs(115),
                },
            );
        }
        attempt = model(&run(&mut j, observe(&calls(&step)[0], label, None)));
    }
    let c = run(&mut j, batch(attempt, 1));
    attempt = model(&run(&mut j, observe(&calls(&c)[0], "latest", None)));
    let records = j.all_records().unwrap();
    let target = route("provider");
    let cfg = config(2000);
    let (_, view) = project_pruned(&records, attempt, &target, &cfg, 0).unwrap();
    let [user, a, instruction, b, latest, result] = view.messages.as_slice() else {
        panic!("expected two summaries and a retained batch")
    };
    assert_eq!(*user, msg("start"));
    assert_eq!(*instruction, steer);
    for (summary, own, other) in [
        (a, "destination A", "destination B"),
        (b, "destination B", "destination A"),
    ] {
        assert!(
            matches!(&summary.parts[..], [ContentPart::Text(s)] if s.starts_with("Earlier work this turn:") && s.contains(own) && !s.contains(other))
        );
    }
    assert_eq!(latest.parts, [call()]);
    assert!(matches!(&result.parts[..], [ContentPart::ToolResult {text, ..}] if text == "latest"));
}

#[test]
fn successive_splits_replay_and_reject_duplicate_or_regressive_cuts() {
    let mut j = MemJournal::new(sid());
    let mut attempt = model(&run(&mut j, submit("never deploy")));
    let cfg = config(2000);
    let target = route("provider");
    let mut prev = Seq(0);
    for i in 0..3 {
        let step = run(
            &mut j,
            done(
                attempt,
                StopReason::ToolUse,
                vec![
                    ContentPart::Text(format!("round {i} ").repeat(1000)),
                    call(),
                ],
            ),
        );
        assert!(project_pruned(&j.all_records().unwrap(), attempt, &target, &cfg, 0).is_none());
        attempt = model(&run(&mut j, observe(&calls(&step)[0], "verified", None)));
        if i == 0 {
            continue;
        }
        let records = j.all_records().unwrap();
        let (entry, view) = project_pruned(&records, attempt, &target, &cfg, 0).unwrap();
        let Entry::ContextPruned {
            turn, keep_from, ..
        } = entry
        else {
            unreachable!()
        };
        assert!(keep_from > prev);
        if i == 2 {
            for keep_from in [prev, Seq(prev.0 - 1)] {
                let plan = CommitPlan::new(
                    &j.head().unwrap(),
                    vec![Entry::ContextPruned {
                        turn,
                        attempt,
                        keep_from,
                        summarize: true,
                    }],
                );
                assert!(matches!(
                    j.commit(plan),
                    Err(JournalError::InvalidTransition(_))
                ));
            }
        }
        prev = keep_from;
        assert_eq!(view.messages[0], msg("never deploy"));
        assert_eq!(view.messages.len(), 4);
        j.commit(CommitPlan::new(&j.head().unwrap(), vec![entry]))
            .unwrap();
        j = j.reopen();
        if i == 2 {
            attempt = model(&run(&mut j, resume("model")));
        }
        let records = j.all_records().unwrap();
        assert_eq!(project_messages(&records, &target, &cfg), view);
        assert!(context::replay_answers(&records, &target).eq([keep_from]));
        assert!(project_pruned(&records, attempt, &target, &cfg, 0).is_none());
    }
}

#[test]
fn overflow_projection_prunes_only_older_active_results() {
    let mut j = MemJournal::new(sid());
    let first = model(&run(&mut j, submit("start")));
    let a = run(
        &mut j,
        done(
            first,
            StopReason::ToolUse,
            vec![reasoning(), call(), named_call(1)],
        ),
    );
    let raw = "🦀".repeat(2_000);
    let span = j
        .write_artifact(ArtifactId("saved".into()), raw.as_bytes().to_vec(), true)
        .unwrap();
    run(&mut j, observe(&calls(&a)[1], &raw, None));
    let steer = msg("keep steering verbatim");
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: steer.clone(),
            wall_ms: WallMs(115),
        },
    );
    let next = run(&mut j, observe(&calls(&a)[0], &raw, Some(span)));
    let b = run(&mut j, batch(model(&next), 1));
    let attempt = model(&run(&mut j, observe(&calls(&b)[0], "latest output", None)));

    let records = j.all_records().unwrap();
    let provider = route("provider");
    let cfg = config(2_000);
    assert_eq!(select_compaction_cut(&records, 0), None);
    let orig = project_messages(&records, &provider, &cfg);
    assert!(orig.needs_compaction);
    let retained = [calls(&a)[0].occ.seq, calls(&b)[0].occ.seq];
    let budget = context::RetryBudget {
        attempt,
        original_bytes: orig.estimated_bytes,
    };
    let (entry, out) = context::project_pruned_with(&records, budget, &provider, &cfg, |answers| {
        // Excerpting two results removes neither assistant position.
        assert_eq!(answers, retained);
        Some(0)
    })
    .unwrap();
    assert_eq!(out.microcompacted, 2);
    assert!(!out.needs_compaction);
    let [user, first, a, b, steering, latest, result] = out.messages.as_slice() else {
        panic!("expected two batches with intervening steering");
    };
    assert_eq!(*user, msg("start"));
    assert_eq!(*steering, steer);
    assert_eq!(first.parts, [reasoning(), call(), named_call(1)]);
    assert_eq!(latest.parts, [call()]);
    assert_eq!(*result, orig.messages[6]);
    for (msg, original) in [(a, &orig.messages[2]), (b, &orig.messages[3])] {
        let [
            ContentPart::ToolResult {
                call_id,
                name,
                text,
                ..
            },
        ] = msg.parts.as_slice()
        else {
            panic!("expected a tool result");
        };
        assert!(
            matches!(&original.parts[..], [ContentPart::ToolResult { call_id: id, name: tool, text, .. }]
            if id == call_id && tool == name && text == &raw)
        );
        let (_, excerpt) = text.split_once('\n').unwrap();
        assert!(!excerpt.is_empty() && excerpt.len() <= 160 && raw.starts_with(excerpt));
    }
    assert!(
        matches!(&a.parts[..], [ContentPart::ToolResult { text, .. }] if text.starts_with("[Artifact saved"))
    );
    assert_eq!(j.all_records().unwrap(), records);
    j.commit(CommitPlan::new(&j.head().unwrap(), vec![entry]))
        .unwrap();
    let saved = j.all_records().unwrap();
    assert_eq!(project_messages(&saved, &provider, &cfg), out);
    assert!(context::replay_answers(&saved, &provider).eq(retained));
    assert!(
        fold_head(sid(), &saved)
            .unwrap()
            .active
            .unwrap()
            .context_pruned
    );

    run(
        &mut j,
        done(
            attempt,
            StopReason::EndTurn,
            vec![reasoning(), ContentPart::Text("done".into())],
        ),
    );
    let req = project_messages(&j.all_records().unwrap(), &provider, &cfg);
    assert_eq!(&req.messages[..out.messages.len()], &out.messages);
}

#[test]
fn overflow_pruning_preserves_an_unknown_outcome_even_if_the_detail_is_omitted() {
    let mut j = MemJournal::new(sid());
    let first = model(&run(&mut j, submit("start")));
    let a = run(&mut j, batch(first, 1));
    let mut observed = observe(&calls(&a)[0], &"no response ".repeat(500), None);
    let Event::ToolObserved { status, .. } = &mut observed else {
        unreachable!()
    };
    *status = ToolStatus::Unknown;
    let next = run(&mut j, observed);
    let b = run(&mut j, batch(model(&next), 1));
    let attempt = model(&run(
        &mut j,
        observe(&calls(&b)[0], "later observation", None),
    ));
    let records = j.all_records().unwrap();
    let (_, view) =
        project_pruned(&records, attempt, &route("provider"), &config(2000), 0).unwrap();
    assert!(matches!(view.messages[2].parts.as_slice(),
        [ContentPart::ToolResult {text, is_error: true, ..}]
        if text.contains("outcome unknown") && text.contains("[Tool output omitted]")));
}

#[test]
fn successive_pruning_must_shrink_the_already_pruned_request() {
    let mut j = MemJournal::new(sid());
    let target = route("provider");
    let cfg = config(2000);
    let mut attempt = model(&run(&mut j, submit("start")));
    let large = "x".repeat(8000);
    for output in [large.as_str(), "ok"] {
        let step = run(&mut j, batch(attempt, 1));
        attempt = model(&run(&mut j, observe(&calls(&step)[0], output, None)));
    }
    let records = j.all_records().unwrap();
    let (entry, first) = project_pruned(&records, attempt, &target, &cfg, 0).unwrap();
    assert!(first.estimated_bytes < project_messages(&records, &target, &cfg).estimated_bytes);
    j.commit(CommitPlan::new(&j.head().unwrap(), vec![entry]))
        .unwrap();
    let mut j = j.reopen();
    attempt = model(&run(&mut j, resume("model")));
    let step = run(&mut j, batch(attempt, 1));
    attempt = model(&run(&mut j, observe(&calls(&step)[0], "latest", None)));
    let records = j.all_records().unwrap();
    let current = project_messages(&records, &target, &cfg);
    assert!(current.messages.starts_with(&first.messages));
    // Only "ok" became eligible, and replacing it with a stub would cost more.
    assert!(project_pruned(&records, attempt, &target, &cfg, 0).is_none());
}

#[test]
fn overflow_pruning_does_not_change_a_signed_prefix() {
    let mut j = MemJournal::new(sid());
    let first = model(&run(&mut j, submit("start")));
    let a = run(&mut j, batch(first, 1));
    let next = run(&mut j, observe(&calls(&a)[0], &"x".repeat(8_000), None));
    let b = run(
        &mut j,
        done(model(&next), StopReason::ToolUse, vec![reasoning(), call()]),
    );
    let attempt = model(&run(&mut j, observe(&calls(&b)[0], "latest output", None)));
    assert!(
        project_pruned(
            &j.all_records().unwrap(),
            attempt,
            &route("provider"),
            &config(2_000),
            0
        )
        .is_none()
    );
}

#[test]
fn deferred_steer_does_not_inherit_the_write_it_follows() {
    let mut j = MemJournal::new(sid());
    let mut start = submit("start");
    let Event::Submit { authority, .. } = &mut start else {
        unreachable!()
    };
    let mut tools = authority.tools().to_vec();
    tools[0].name = "write".into();
    *authority = Authority::new(authority.model().clone(), tools, [0; 32]);
    let attempt = model(&run(&mut j, start));
    let write = ContentPart::ToolCall {
        id: "write".into(),
        name: "write".into(),
        args: json!({"path":"changed.rs"}),
        replay: None,
    };
    let step = run(&mut j, done(attempt, StopReason::ToolUse, vec![write]));
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: msg("follow this"),
            wall_ms: WallMs(121),
        },
    );
    let mut result = observe(&calls(&step)[0], "written", None);
    if let Event::ToolObserved { evidence, .. } = &mut result {
        *evidence = ToolEvidence::publication(vec!["changed.rs".into()]);
    }
    run(&mut j, result);
    let mut transcript = Transcript::new();
    for record in j.all_records().unwrap() {
        assert!(transcript.apply(&record));
    }
    let [.., result, steer] = transcript.items() else {
        panic!()
    };
    assert_eq!(result.id.seq, steer.id.seq);
    assert_eq!(transcript.change_paths(result.id).unwrap(), ["changed.rs"]);
    assert_eq!(transcript.change_paths(steer.id), None);
}

#[test]
fn mid_batch_steer_projects_after_all_tool_results() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("start")));
    let step = run(&mut j, batch(attempt, 2));
    let batch = calls(&step);
    run(&mut j, observe(&batch[1], "second", None));
    let steer = msg("follow this");
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: steer.clone(),
            wall_ms: WallMs(121),
        },
    );
    let mut transcript = Transcript::new();
    for rec in j.all_records().unwrap() {
        assert!(transcript.apply(&rec));
    }
    assert_eq!(transcript.queued_steers().collect::<Vec<_>>(), [&steer]);
    assert!(matches!(
        transcript.items().last().unwrap().kind,
        ItemKind::Tool { .. }
    ));
    run(&mut j, observe(&batch[0], "first", None));
    for rec in j.all_records().unwrap() {
        assert!(transcript.apply(&rec));
    }
    assert_eq!(transcript.queued_steers().len(), 0);
    assert!(
        transcript
            .items()
            .windows(2)
            .all(|pair| pair[0].id < pair[1].id)
    );
    assert!(
        matches!(&transcript.items().last().unwrap().kind, ItemKind::Steer(msg) if msg == &steer)
    );

    let out = project_messages(
        &j.all_records().unwrap(),
        &route("provider"),
        &config(5_000),
    );
    let [input, assistant, first, second, projected] = out.messages.as_slice() else {
        panic!("expected input, tool batch, and steering");
    };
    assert_eq!(*input, msg("start"));
    assert_eq!(assistant.parts, [call(), named_call(1)]);
    for (msg, want) in [(first, "first"), (second, "second")] {
        assert_eq!(msg.role, Role::Tool);
        assert!(matches!(&msg.parts[..], [ContentPart::ToolResult { text, .. }] if text == want));
    }
    assert_eq!(*projected, steer);
}

#[test]
fn steer_admitted_during_generation_preserves_signed_assistant_and_tool_prefix() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("start")));
    let input_rev = j.head().unwrap().rev;
    let steer = msg("follow this");
    run(
        &mut j,
        Event::Steer {
            turn: TurnId(1),
            key: None,
            input: steer.clone(),
            wall_ms: WallMs(110),
        },
    );
    let step = run(
        &mut j,
        done(attempt, StopReason::ToolUse, vec![reasoning(), call()]),
    );
    let next = run(&mut j, observe(&calls(&step)[0], "done", None));
    let records = j.all_records().unwrap();
    assert!(records.iter().any(|rec| matches!(rec.entry,
        Entry::AssistantCommitted { input_rev: rev, .. } if rev == input_rev
    )));
    let provider = route("provider");
    let out = project_messages(&records, &provider, &config(50_000));
    let [input, assistant, result, projected] = out.messages.as_slice() else {
        panic!("expected input, signed assistant, result, and steering");
    };
    assert_eq!(*input, msg("start"));
    assert_eq!(assistant.parts, [reasoning(), call()]);
    assert_eq!(result.role, Role::Tool);
    assert_eq!(*projected, steer);
    finish(&mut j, model(&next));
    let later = project_messages(&j.all_records().unwrap(), &provider, &config(50_000));
    assert!(later.messages.starts_with(&out.messages));
}
