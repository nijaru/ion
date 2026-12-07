use std::{cell::Cell, future::pending, path::PathBuf};

use ion_tui::{SkillCommand, TerminalStart, TuiHost, run_terminal_with_host};

use super::*;

#[derive(Default)]
struct Host(Cell<bool>);

impl TuiHost for Host {
    async fn discover_skills(&self, _: PathBuf) -> Result<Vec<SkillCommand>, String> {
        if !self.0.replace(true) {
            println!("ION_SKILLS_DISCOVERING");
            pending::<()>().await;
        }
        Ok(vec![SkillCommand {
            name: "review".into(),
            path: "review/SKILL.md".into(),
        }])
    }

    async fn expand_skill(&self, _: SkillCommand, _: String) -> Result<String, String> {
        println!("ION_SKILL_READING");
        pending().await
    }
}

pub(super) async fn fixture() {
    let provider = Arc::new(ScriptedProvider::new([Response {
        parts: vec![ContentPart::Text("NEW_PROMPT_ACCEPTED".into())],
        stop: StopReason::EndTurn,
        response_id: None,
        usage: None,
    }]));
    let rt = Runtime::builder(
        provider.clone(),
        ModelRef {
            model: ModelId("skill-test".into()),
            provider: ProviderId("fixture".into()),
        },
    )
    .build()
    .unwrap();
    let mut session = rt.open_memory().await.unwrap();
    run_terminal_with_host(
        &mut session,
        Mode::Fullscreen,
        &Host::default(),
        TerminalStart::default(),
    )
    .await
    .unwrap();
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].messages.last().unwrap().parts,
        [ContentPart::Text("new draft".into())]
    );
    session.close().await.unwrap();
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
    pty.send("/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}
