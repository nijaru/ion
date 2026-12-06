use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

use ion_runtime::{CloseMode, Session};
use ion_tui::{ModelRoute, PickerRow, StatusOptions, ToolDisplay, TuiHost, run_terminal_with_host};

use super::*;

struct Host<'a> {
    provider: Arc<Provider>,
    saved: &'a Path,
    opens: RefCell<Vec<Option<String>>>,
    scans: RefCell<Vec<PathBuf>>,
    saves: RefCell<Vec<ToolDisplay>>,
    status_saves: RefCell<Vec<StatusOptions>>,
}

impl TuiHost for Host<'_> {
    async fn discover_files(&self, cwd: PathBuf) -> Vec<String> {
        self.scans.borrow_mut().push(cwd.clone());
        let name = cwd.file_name().unwrap().to_str().unwrap();
        if name == "initial" {
            return std::future::pending().await;
        }
        vec![format!("{name}-workspace.txt")]
    }

    fn models(&self) -> Vec<PickerRow<String>> {
        vec![
            row("workflow/switch-model"),
            PickerRow {
                available: false,
                ..row("other/unavailable")
            },
        ]
    }

    fn model(&self, id: &str) -> Result<ModelRoute, String> {
        let name = id.strip_prefix("workflow/").ok_or("unexpected provider")?;
        Ok((self.provider.clone(), model(name)))
    }

    fn tool_display(&self) -> ToolDisplay {
        ToolDisplay {
            grouped: false,
            inline_diffs: true,
        }
    }

    fn save_tool_display(&self, display: ToolDisplay) -> Result<(), String> {
        self.saves.borrow_mut().push(display);
        Ok(())
    }

    fn status_options(&self) -> StatusOptions {
        StatusOptions {
            show_tokens: false,
            show_cache_hit: true,
        }
    }

    fn save_status_options(&self, opts: StatusOptions) -> Result<(), String> {
        self.status_saves.borrow_mut().push(opts);
        Ok(())
    }

    async fn sessions(&self) -> Result<Vec<PickerRow<String>>, String> {
        Ok(vec![row("saved-context")])
    }

    async fn open(&self, _: &Session, id: Option<&str>) -> Result<Session, String> {
        self.opens.borrow_mut().push(id.map(str::to_owned));
        let rt = runtime(
            self.provider.clone(),
            if id.is_some() { "saved" } else { "fresh" },
            self.saved.parent().unwrap(),
        );
        let session = match id {
            Some("saved-context") => rt.open_existing(self.saved).await,
            None => rt.open_memory().await,
            _ => return Err("unexpected session".into()),
        };
        session.map_err(|err| err.to_string())
    }
}

fn row(id: &str) -> PickerRow<String> {
    PickerRow {
        id: id.into(),
        label: id.into(),
        available: true,
    }
}

fn model(id: &str) -> ModelRef {
    ModelRef {
        provider: ProviderId("workflow".into()),
        model: ModelId(id.into()),
    }
}

fn runtime(provider: Arc<Provider>, id: &str, dir: &Path) -> Runtime {
    Runtime::builder(provider, model(id))
        .cwd(dir.join(id))
        .build()
        .unwrap()
}

pub(super) async fn fixture(dir: &Path) {
    let provider = Arc::new(Provider(ScriptedProvider::new((0..3).map(|i| Response {
        parts: vec![ContentPart::Text(format!("reply {i}"))],
        stop: StopReason::EndTurn,
        usage: None,
        response_id: None,
    }))));
    for name in ["initial", "fresh", "saved"] {
        std::fs::create_dir_all(dir.join(name)).unwrap();
    }
    let saved = dir.join("saved.db");
    let rt = runtime(provider.clone(), "initial", dir);
    let mut session = rt.open_memory().await.unwrap();
    session.prompt("SEED_INITIAL").await.unwrap();
    let s = rt.open_or_create(&saved).await.unwrap();
    s.prompt("SEED_SAVED").await.unwrap();
    s.close().await.unwrap();

    let host = Host {
        provider: provider.clone(),
        saved: &saved,
        opens: RefCell::default(),
        scans: RefCell::default(),
        saves: RefCell::default(),
        status_saves: RefCell::default(),
    };
    run_terminal_with_host(&mut session, Mode::Inline, &host, None)
        .await
        .unwrap();
    assert_eq!(
        host.opens.into_inner(),
        [None, None, Some("saved-context".into())]
    );
    assert_eq!(
        host.saves.into_inner(),
        [
            ToolDisplay {
                grouped: false,
                inline_diffs: false
            },
            ToolDisplay {
                grouped: true,
                inline_diffs: false
            },
        ]
    );
    assert_eq!(
        host.status_saves.into_inner(),
        [
            StatusOptions {
                show_tokens: true,
                show_cache_hit: true
            },
            StatusOptions {
                show_tokens: true,
                show_cache_hit: false
            },
        ]
    );
    let dir = dir.canonicalize().unwrap();
    assert_eq!(
        host.scans.into_inner(),
        [dir.join("initial"), dir.join("fresh"), dir.join("saved")]
    );
    assert_eq!(session.settings().await.unwrap().model, model("saved"));
    assert!(session.status().await.unwrap().1.is_none());
    let journal = session.page(ion_core::Seq(0), 64).await.unwrap();
    assert!(journal.iter().any(|r| matches!(
        r.entry,
        ion_core::Entry::TurnEnded {
            outcome: ion_core::TurnOutcome::Stopped,
            ..
        }
    )));
    assert_eq!(provider.0.requests().len(), 2);
    session.close_with(CloseMode::StopAndJoin).await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    println!("ION_FIXTURE_OK");
}

#[test]
fn slash_workflow_uses_live_pickers_and_quits_during_a_turn() {
    let mut pty = Pty::open("workflow");
    pty.wait_for("workflow/initial");
    pty.send("/tools\r");
    pty.wait_for("Tools: ungrouped, inline diffs");
    pty.wait_for("\x1b[?2026l");
    pty.send("/tools minimal\r");
    pty.wait_for("\x1b[?2026l");
    pty.send("@old");
    pty.wait_for("@old");
    pty.send("\x03");
    pty.wait_for("Ctrl-C again to exit");
    pty.send("/help\r");
    pty.wait_for("/compact [instructions]");
    pty.send("/compact keep the seed\r");
    pty.wait_for("Compacting context");
    pty.send("after compact\x1b[13;3u");
    pty.wait_for("1 queued");
    pty.send("\x1b");
    pty.wait_for("prompt restored");
    pty.send("\x03");
    pty.wait_for("Ctrl-C again to exit");
    pty.send("/m");
    pty.wait_for("Switch active model route");
    pty.send("\t\r");
    pty.wait_for("switch-model");
    pty.wait_for("other/unavailable");
    pty.wait_for("\x1b[?2026l");
    pty.send("\r");
    pty.wait_for("workflow/switch-model");
    pty.send("\x10");
    pty.wait_for("switch-model");
    pty.wait_for("\x1b[?2026l");
    pty.send("\x1b");
    pty.wait_for("\x1b[?25h");
    pty.send("/thinking high\r");
    pty.wait_for("high");
    pty.wait_for("\x1b[?2026l");
    pty.send("\x1b[Z");
    pty.wait_for("\x1b[?2026l");
    pty.send("/thinking\r");
    pty.wait_for("Thinking (6/6)");
    pty.wait_for("\x1b[?2026l");
    pty.send("\x1b[A");
    pty.wait_for("\x1b[1mhigh");
    pty.wait_for("\x1b[?2026l");
    pty.send("\r");
    pty.wait_for("\x1b[?25h");
    pty.send("/status tokens on\r");
    pty.wait_for("Status: tokens on, cache on");
    pty.send("/new\r");
    pty.wait_for("workflow/fresh");
    pty.send("/tools\r");
    pty.wait_for("Tools: ungrouped, minimal");
    pty.send("@fr");
    pty.wait_for("@fresh-workspace.txt");
    pty.send("\x03/clear\r/sessions\r");
    pty.wait_for("saved-context");
    pty.wait_for("\x1b[?2026l");
    pty.send("\r");
    pty.wait_for("SEED_SAVED");
    pty.wait_for("workflow/saved");
    pty.send("/status\r");
    pty.wait_for("Status: tokens on, cache on");
    pty.send("@sa");
    pty.wait_for("@saved-workspace.txt");
    pty.send("\x03BLOCKPROMPT\r");
    pty.wait_for("Working");
    pty.send("/foo\r");
    pty.wait_for("Unknown command \"/foo\". Type /help for commands.");
    pty.send("/tools group\r/status cache off\r/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}
