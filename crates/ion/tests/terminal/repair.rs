use super::*;
use ion_agent::CompactOutcome;

// Deliberately omit the user constraint: it must survive a lossy summary.
const SUMMARY: &str = "Shipping repaired.";

pub(super) async fn fixture(terminal: bool) {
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
    if terminal {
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
    let home = tempfile::tempdir().unwrap();
    let mut pty = Pty::open_in("shipping", Some(home.path()));
    pty.wait_visible("shipping");
    pty.send(&format!("{}\r", shipping::PROMPT));
    pty.wait_visible(shipping::REPLY);
    pty.send("/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn sdk_repairs_shipping() {
    // Run the SDK directly, but isolate process-wide shell spill paths as for the TUI.
    let home = tempfile::tempdir().unwrap();
    let mut pty = Pty::open_in("sdk", Some(home.path()));
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}
