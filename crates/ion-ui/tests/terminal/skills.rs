use std::{cell::Cell, future::pending, path::PathBuf};

use ion_ui::{SkillCommand, TerminalStart, TuiHost, run_terminal_with_host};

use super::*;

#[derive(Default)]
struct Host {
    discovered: Cell<bool>,
    reading: Arc<tokio::sync::Notify>,
}

impl TuiHost for Host {
    async fn discover_skills(&self, _: PathBuf) -> Result<Vec<SkillCommand>, String> {
        if !self.discovered.replace(true) {
            println!("ION_SKILLS_DISCOVERING");
            pending::<()>().await;
        }
        Ok(vec![SkillCommand {
            name: "review".into(),
            path: "review/SKILL.md".into(),
        }])
    }

    async fn expand_skill(&self, _: SkillCommand, args: String) -> Result<String, String> {
        match args.as_str() {
            "later" => self.reading.notify_one(),
            "later edited" => return Ok(format!("expanded: {args}")),
            _ => println!("ION_SKILL_READING"),
        }
        pending().await
    }
}

pub(super) async fn fixture() {
    use futures_util::{StreamExt, stream};

    let host = Host::default();
    let reading = host.reading.clone();
    let done = |text: &str, stop| {
        Ok(StreamEvent::Done(Response {
            parts: vec![ContentPart::Text(text.into())],
            stop,
            response_id: None,
            usage: None,
        }))
    };
    // Hold the response until the dependent skill is actually being read.
    let first: EventStream = Box::pin(
        stream::iter([Ok(StreamEvent::TextDelta("NEW_PROMPT_ACCEPTED".into()))]).chain(
            stream::once(async move {
                reading.notified().await;
                done("partial", StopReason::MaxTokens)
            }),
        ),
    );
    let retry: EventStream = Box::pin(stream::iter([done("RETRY_ACCEPTED", StopReason::EndTurn)]));
    let provider = Arc::new(ScriptedProvider::from_streams([Ok(first), Ok(retry)]));
    let rt = Runtime::builder(
        provider.clone(),
        ModelRef {
            model: ModelId("skill-test".into()),
            provider: ProviderId("fixture".into()),
        },
    )
    .build()
    .unwrap();
    let mut tasks = ion_ui::Tasks::new(rt.open_memory().await.unwrap(), host);
    run_terminal_with_host(&mut tasks, Mode::Fullscreen, TerminalStart::default())
        .await
        .unwrap();
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[1].messages.last().unwrap().parts,
        [ContentPart::Text("expanded: later edited".into())]
    );
    assert_eq!(
        reqs[0].messages.last().unwrap().parts,
        [ContentPart::Text("new draft".into())]
    );
    tasks.close(ion_agent::CloseMode::Drain).await.unwrap();
    println!("ION_FIXTURE_OK");
}

#[test]
fn skill_enter_keeps_the_terminal_responsive_during_discovery_and_read() {
    let mut pty = Pty::open("skills");
    pty.wait_for("skill-test");
    pty.send("/skill:review task\r");
    pty.wait_for("ION_SKILLS_DISCOVERING");
    pty.send("\x1b");
    pty.wait_for("Skill invocation cancelled");
    pty.resize(80, 20);
    pty.wait_for("/skill:review task");

    pty.send("\r");
    pty.wait_for("ION_SKILL_READING");
    pty.send("\x15new draft");
    pty.wait_for("new draft");
    pty.send("\r");
    pty.wait_for("NEW_PROMPT_ACCEPTED");
    pty.send("/skill:review later\x1b[13;3u");
    pty.wait_visible("Queued prompt restored");
    assert!(
        pty.parser
            .screen()
            .contents()
            .contains("/skill:review later")
    );
    pty.send(" edited\r");
    pty.wait_for("RETRY_ACCEPTED");
    pty.send("/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}
