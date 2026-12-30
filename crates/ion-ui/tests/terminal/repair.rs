use super::*;
use ion_agent::CompactOutcome;

// Deliberately omit the user constraint: it must survive a lossy summary.
const SUMMARY: &str = "Shipping repaired.";

pub(super) async fn fixture(scenario: &str) {
    let root = std::env::current_dir().unwrap();
    shipping::setup(&root);
    let steps = shipping::steps();
    let calls = steps.iter().map(|(id, name, args, _)| Response {
        parts: vec![ContentPart::ToolCall {
            id: (*id).into(),
            name: (*name).into(),
            args: args.clone(),
            replay: None,
        }],
        stop: StopReason::ToolUse,
        usage: None,
        response_id: None,
    });
    let replies = [shipping::REPLY, SUMMARY, "Confirmed."].map(|text| Response {
        parts: vec![ContentPart::Text(text.into())],
        stop: StopReason::EndTurn,
        usage: None,
        response_id: None,
    });
    let provider = Arc::new(ScriptedProvider::new(calls.chain(replies)));
    let rt = Runtime::builder(
        provider.clone(),
        ModelRef {
            provider: ProviderId("offline".into()),
            model: ModelId("shipping".into()),
        },
    )
    .cwd(root.join("workspace"))
    .tools(ion_harness::tools())
    .build()
    .unwrap();
    let db = root.join("shipping.db");
    let session = rt.open_or_create(&db).await.unwrap();
    if scenario == "shipping" {
        run_terminal_with_mode(&session, Mode::Inline)
            .await
            .unwrap();
    } else {
        let out = session.prompt(shipping::PROMPT).await.unwrap();
        assert_eq!(out.text, shipping::REPLY);
    }
    assert_eq!(
        session.compact(None).await.unwrap(),
        CompactOutcome::Compacted
    );
    session.close().await.unwrap();
    let session = rt.open_existing(&db).await.unwrap();
    if scenario == "review" {
        let history = session.history().unwrap();
        let rev = history.rev().unwrap();
        run_terminal_with_mode(&session, Mode::Inline)
            .await
            .unwrap();
        assert_eq!(
            history.rev().unwrap(),
            rev,
            "inspection must not submit a turn"
        );
    }
    assert_eq!(
        session
            .prompt("What must stay unchanged?")
            .await
            .unwrap()
            .text,
        "Confirmed."
    );
    session.close().await.unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), steps.len() + 3);
    assert_eq!(
        requests[0].messages.last().unwrap().parts,
        [ContentPart::Text(shipping::PROMPT.into())]
    );
    shipping::verify(&root, |i, id, view| {
        let [
            ContentPart::ToolResult {
                call_id,
                name,
                text,
                is_error,
                ..
            },
        ] = requests[i + 1].messages.last().unwrap().parts.as_slice()
        else {
            panic!("expected tool result")
        };
        assert_eq!(call_id, id);
        assert_eq!(name, steps[i].1);
        assert_eq!(*is_error, i == 0);
        assert_eq!(text, view);
    });
    let summary_input = serde_json::to_string(&requests[steps.len() + 1].messages).unwrap();
    assert!(summary_input.contains("Keep express_fee unchanged."));
    let resumed = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert!(resumed.contains(SUMMARY));
    assert!(resumed.contains("Keep express_fee unchanged."));
    assert!(resumed.len() < 4096, "replayed {} bytes", resumed.len());
    println!("ION_FIXTURE_OK");
}

#[test]
fn terminal_repairs_shipping() {
    let mut pty = Pty::open("shipping");
    pty.wait_visible("shipping");
    pty.send(&format!("{}\r", shipping::PROMPT));
    pty.wait_visible(shipping::REPLY);
    let frame = pty.parser.screen().contents();
    assert!(
        frame.contains("exit 1 · FAIL shipping.sh:5 expected free shipping at 50, got 5"),
        "{frame}"
    );
    assert!(
        frame.contains("Edit shipping.sh") && !frame.contains("free_threshold"),
        "{frame}"
    );
    pty.send("\x0f");
    pty.wait_visible("Tool output expanded");
    pty.send("/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn review_reopened_shipping_repair_without_sending() {
    use ion_session::{Entry, Seq, SqliteHistory};

    let mut pty = Pty::open("review");
    pty.wait_visible(shipping::REPLY);
    let db = SqliteHistory::open(pty.home.path().join("shipping.db")).unwrap();
    let results = db.page(Seq(0), 64).unwrap();
    let seq = |id: &str| {
        results
            .iter()
            .find(|r| matches!(&r.entry, Entry::ToolResult { call_id, .. } if call_id == id))
            .unwrap()
            .seq
            .0
    };
    let (failed, edit, passed) = (seq("before"), seq("fix"), seq("after"));
    assert!(failed < edit && edit < passed);
    let before = format!("#{failed} failed");
    let after = format!("#{passed} ok");
    pty.send("\x1b[200~keep this\nparked note\x1b[201~");
    pty.wait_visible("parked note");
    pty.send("\x1be");
    pty.wait_visible("Command history");
    let frame = pty.parser.screen().contents();
    for result in [&before, &after] {
        assert!(
            frame
                .lines()
                .any(|l| l.contains(result) && l.contains("'bash check.sh | tee check.log'")),
            "{frame}"
        );
    }
    assert!(frame.contains("FAIL shipping.sh:5"), "{frame}");
    pty.send("shipping.sh:5");
    pty.wait_visible(&format!("› {before}"));
    pty.send("\r");
    pty.wait_visible("FAIL shipping.sh:5 expected free shipping at 50, got 5");
    let frame = pty.parser.screen().contents();
    assert!(
        frame.starts_with(&format!("Output 1/4 · {before}")),
        "{frame}"
    );
    // This line is absent from the failed command's bounded preview.
    pty.send("\x1b[102;6ufee_at_threshold=5\r");
    pty.wait_visible("boundary: threshold=50 fee_at_threshold=5");
    assert!(pty.parser.screen().contents().starts_with("Output 2/"));
    pty.send("\x1b[27u\x1b[27u\x1b[27u");
    pty.wait_visible("parked note");

    pty.send("\x1bc");
    pty.wait_visible("Recorded edits and writes");
    let frame = pty.parser.screen().contents();
    assert!(
        frame
            .lines()
            .any(|line| line.contains(&format!("#{edit} ")) && line.contains("shipping.sh"))
            && frame.contains(&format!("Bash before: {before} · after: {after}")),
        "{frame}"
    );
    assert!(
        frame.contains("← bash before") && frame.contains("→ bash after"),
        "{frame}"
    );
    let (height, width) = pty.parser.screen().size();
    pty.resize(42, 20);
    pty.send("failed");
    pty.wait_visible("Esc clear");
    let frame = pty.parser.screen().contents();
    assert!(
        frame
            .lines()
            .any(|l| l.contains("›") && l.contains("shipping.sh") && !l.contains('…')),
        "{frame}"
    );
    let text = frame.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        text.contains(&format!("Bash before: {before} · after: {after}")),
        "{frame}"
    );
    pty.send("\x1b[27u");
    pty.wait_visible("Type to filter");
    pty.resize(width, height);
    pty.send("shipping");
    pty.wait_visible("Esc clear");
    for (key, result) in [("\x1b[D", &before), ("\x1b[C", &after)] {
        pty.send(key);
        pty.wait_visible(&format!("Output 1/4 · {result}"));
        pty.send("\x1b[27u");
        pty.wait_visible(&format!("› #{edit} "));
        assert!(pty.parser.screen().contents().contains("Esc clear"));
    }
    pty.send("\r");
    pty.wait_visible("History · Esc back");
    let frame = pty.parser.screen().contents();
    assert!(
        frame.contains("-    if (( $1 > free_threshold")
            && frame.contains("+    if (( $1 >= free_threshold"),
        "{frame}"
    );
    pty.send("r");
    pty.wait_visible(&format!(
        "Revise the change to \"shipping.sh\" (result #{edit})"
    ));
    pty.send("\x1b[200~Keep express pricing intact\x1b[201~");
    pty.wait_visible("Keep express pricing intact");
    // Undo the paste and then the suggestion to restore the parked draft.
    pty.send("\x1b[45;5u\x1b[45;5u");
    pty.wait_visible("parked note");
    assert!(pty.parser.screen().contents().contains("keep this"));

    pty.send("\x1be");
    pty.wait_visible(&format!("› {after}"));
    pty.send("\r");
    pty.wait_visible("Output 1/");
    pty.send("\x1b[1;5F");
    pty.wait_visible("PASS free shipping at 50");
    let frame = pty.parser.screen().contents();
    assert!(
        frame.starts_with(&format!("Output 4/4 · {after}")),
        "{frame}"
    );
    pty.send("\x1b[27u\x1b[27u");
    pty.wait_visible("parked note");
    pty.send("!");
    pty.wait_visible("parked note!");
    pty.send("\x03/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn sdk_repairs_shipping() {
    // Run the SDK directly, but isolate process-wide shell spill paths as for the TUI.
    let mut pty = Pty::open("sdk");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}
