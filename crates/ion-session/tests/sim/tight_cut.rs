use super::compaction::{cut, tight, worked};
use super::*;

#[test]
fn markup_is_not_a_skill_and_keeps_the_final_constraint() {
    let task = "Keep \"archive\" unchanged.";
    let input = format!("<skills>{}</skills>\n\n{task}", "reference ".repeat(800));
    let mut j = MemJournal::new(sid());
    worked(&mut j, TurnId(1), &input, "ok", "done");
    let records = j.all_records().unwrap();
    let plan = prepare_compaction_prefix(&records, &tight(8000), None).unwrap();
    assert!(plan.recent_inputs.iter().any(|line| line.contains(task)));
    let summary = cut(&mut j, &tight(400));
    assert!(summary.contains(task), "{summary}");
    assert!(
        summary.contains("[1 earlier paragraph(s) omitted]"),
        "{summary}"
    );
}

/// An attached block can outgrow the room by itself, but the words the user typed
/// after it still outrank every observation.
#[test]
fn an_oversized_attached_block_still_keeps_the_trailing_request() {
    let block = format!(
        "<skill name=\"report\" location=\"/tmp/report/SKILL.md\">\nReferences are relative to /tmp/report.\n\n{}\n</skill>",
        "Use </skill> in the example. Verify every figure against the ledger. ".repeat(200)
    );
    let task = "Summarize the sample.";
    let mut j = MemJournal::new(sid());
    worked(
        &mut j,
        TurnId(1),
        &format!("{block}\n\n{task}"),
        "ok",
        "done",
    );
    let cfg = tight(300);
    let summary = cut(&mut j, &cfg);
    assert!(summary.contains(&format!("User: {task}")), "{summary}");
    assert!(!summary.contains("Verify every figure"), "{summary}");
    assert!(summary.contains("[instruction omitted"), "{summary}");
}

/// The skill envelope ends at `</skill>`, so every trailing paragraph of the user's
/// request survives whole, not just the last one.
#[test]
fn a_skill_envelope_keeps_every_trailing_paragraph() {
    let block = format!(
        "<skill name=\"report\" location=\"/tmp/report/SKILL.md\">\nReferences are relative to /tmp/report.\n\n{}\n</skill>",
        "Verify every figure against the ledger. ".repeat(200)
    );
    let mut j = MemJournal::new(sid());
    worked(
        &mut j,
        TurnId(1),
        &format!("{block}\n\nDo not modify files.\n\nSummarize the result."),
        "ok",
        "done",
    );
    let cfg = tight(400);
    let summary = cut(&mut j, &cfg);
    assert!(
        summary.contains("User: Do not modify files.\n\nSummarize the result."),
        "{summary}"
    );
    assert!(!summary.contains("Verify every figure"), "{summary}");
}

/// With no trailing arguments nothing follows the skill envelope, so the block is
/// named as omitted instead of lifting a paragraph out of its body.
#[test]
fn a_skill_without_arguments_never_labels_its_body_as_the_user() {
    let block = format!(
        "<skill name=\"report\" location=\"/tmp/report/SKILL.md\">\nReferences are relative to /tmp/report.\n\n{}\n\nAlways cite the ledger.\n</skill>",
        "Verify every figure against the ledger. ".repeat(200)
    );
    let mut j = MemJournal::new(sid());
    worked(&mut j, TurnId(1), &block, "ok", "done");
    let cfg = tight(400);
    let summary = cut(&mut j, &cfg);
    assert!(!summary.contains("Always cite the ledger"), "{summary}");
    assert!(!summary.contains("</skill>"), "{summary}");
    assert!(!summary.contains("Verify every figure"), "{summary}");
    assert!(summary.contains("[instruction omitted"), "{summary}");
}

/// A tight cut reserves the observation status ahead of a long tool name: a clipped
/// `Unknown` reads as a settled effect.
#[test]
fn a_tight_cut_keeps_a_long_tool_name_without_clipping_its_status() {
    let name = "mcp__remote__a_very_long_tool_name_that_cannot_stay_whole".repeat(3);
    let auth = Authority::new(
        auth("model").model().clone(),
        vec![ToolFingerprint {
            name: name.clone(),
            schema_hash: [0; 32],
            implementation_hash: [0; 32],
            replay: ReplayPolicy::Unsafe,
        }],
        [0; 32],
    );
    let mut j = MemJournal::new(sid());
    let a = model(&run(
        &mut j,
        Event::Submit {
            key: None,
            input: msg("Send the receipt once."),
            authority: auth,
            wall_ms: WallMs(100),
        },
    ));
    let step = run(
        &mut j,
        done_for(
            TurnId(1),
            a,
            StopReason::ToolUse,
            vec![ContentPart::ToolCall {
                id: "send-1".into(),
                name,
                args: json!({}),
                replay: None,
            }],
        ),
    );
    let mut observed = observe(&calls(&step)[0], "no reply from service", None);
    if let Event::ToolObserved { status, .. } = &mut observed {
        *status = ToolStatus::Unknown;
    }
    let next = run(&mut j, observed);
    finish(&mut j, model(&next));
    let cfg = tight(300);
    let summary = cut(&mut j, &cfg);
    assert!(summary.contains("(Unknown)"), "{summary}");
    assert!(
        summary.contains("Tool (Unknown) mcp__remote__"),
        "{summary}"
    );
    assert!(
        summary.contains("User: Send the receipt once."),
        "{summary}"
    );
}
