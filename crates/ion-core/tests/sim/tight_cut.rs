use super::compaction::{cut, tight, worked};
use super::*;

/// An attached block can outgrow the room by itself, but the words the user typed
/// after it still outrank every observation.
#[test]
fn an_oversized_attached_block_still_keeps_the_trailing_request() {
    let block = format!(
        "<skill name=\"report\" location=\"/tmp/report/SKILL.md\">\nReferences are relative to /tmp/report.\n\n{}\n</skill>",
        "Verify every figure against the ledger. ".repeat(200)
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
