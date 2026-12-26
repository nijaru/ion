use super::*;

fn send(id: &str, from: &str, kind: MailKind) -> Event {
    Event::AgentMessage {
        turn: TurnId(1),
        mail: Mail {
            id: id.into(),
            from: from.into(),
            to: "local".into(),
            kind,
        },
        text: "decision".into(),
    }
}

#[test]
fn quiet_input_is_not_a_request_for_another_model_call() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("start")));
    let note = send("note", "peer", MailKind::Note { quiet: true });
    assert!(run(&mut j, note.clone()).effect.is_none());
    let mut j = j.reopen();
    assert!(plan(&j, note.clone()).is_err());
    let active = j.head().unwrap().active.unwrap();
    assert!(active.quiet_pending && !active.steer_pending);
    finish(&mut j, attempt);
    assert!(plan(&j, note).is_err());
}

#[test]
fn question_correlates_exactly_once_even_before_the_sending_tool_returns() {
    let mut j = MemJournal::new(sid());
    let attempt = model(&run(&mut j, submit("start")));
    let tool = run(&mut j, batch(attempt, 1));
    let call = &calls(&tool)[0];
    j.commit(CommitPlan::new(
        &j.head().unwrap(),
        vec![Entry::MessageIntent {
            turn: TurnId(1),
            occ: call.occ,
            mail: Mail {
                id: "q".into(),
                from: "local".into(),
                to: "peer".into(),
                kind: MailKind::Question,
            },
        }],
    ))
    .unwrap();
    let reply = |id, from| {
        send(
            id,
            from,
            MailKind::Reply {
                question: "q".into(),
            },
        )
    };
    assert!(plan(&j, reply("r", "third")).is_err());
    assert!(run(&mut j, reply("r", "peer")).effect.is_none());
    let mut j = j.reopen();
    assert!(plan(&j, reply("r2", "peer")).is_err());
    let attempt = model(&run(&mut j, observe(call, "accepted", None)));
    finish(&mut j, attempt);
    let entries = j.all_records().unwrap();
    let message = entries
        .iter()
        .find(|r| matches!(r.entry, Entry::AgentMessage { .. }))
        .unwrap();
    assert!(matches!(entries.iter().rev().find_map(|r| match r.entry {
        Entry::AssistantCommitted{input_rev,..} => Some(input_rev), _=>None,
    }),Some(rev) if rev >= message.seq));
}

#[test]
fn message_intent_disables_replay_even_inside_an_idempotent_tool() {
    let mut j = MemJournal::new(sid());
    let auth = auth_with("model", [0; 32], ReplayPolicy::Idempotent);
    let mut start = submit("start");
    if let Event::Submit { authority, .. } = &mut start {
        *authority = auth.clone();
    }
    let attempt = model(&run(&mut j, start));
    let tool = run(&mut j, batch(attempt, 1));
    let occ = calls(&tool)[0].occ;
    j.commit(CommitPlan::new(
        &j.head().unwrap(),
        vec![Entry::MessageIntent {
            turn: TurnId(1),
            occ,
            mail: Mail {
                id: "post".into(),
                from: "local".into(),
                to: "peer".into(),
                kind: MailKind::Note { quiet: false },
            },
        }],
    ))
    .unwrap();
    let mut j = j.reopen();
    let mut recovery = resume("model");
    if let Event::Resume { authority, .. } = &mut recovery {
        *authority = auth;
    }
    let resumed = run(&mut j, recovery);
    assert!(resumed.records.iter().any(|r| matches!(
        r.entry,
        Entry::ToolResult {
            status: ToolStatus::Unknown,
            ..
        }
    )));
    finish(&mut j, model(&resumed));
}
