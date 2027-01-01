use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

use ion_agent::{CloseMode, Session};
use ion_harness::SessionTarget;
use ion_harness::routes::ModelRoute;
use ion_tui::PickerRow;
use ion_ui::{TerminalStart, TuiHost, UiPrefs, run_terminal_with_host};

use super::*;

struct Host<'a> {
    provider: Arc<Provider>,
    saved: &'a Path,
    saved_id: ion_session::SessionId,
    saved_rev: ion_session::Seq,
    opens: RefCell<Vec<Option<String>>>,
    scans: RefCell<Vec<PathBuf>>,
    saves: RefCell<Vec<UiPrefs>>,
    scopes: RefCell<Vec<Option<PathBuf>>>,
}

impl TuiHost for &Host<'_> {
    fn on_quit(&self, session: &ion_agent::Session) {
        session.request_close(CloseMode::StopAndJoin);
    }

    async fn discover_files(&self, cwd: PathBuf, _query: String) -> ion_harness::FileMatches {
        self.scans.borrow_mut().push(cwd.clone());
        let name = cwd.file_name().unwrap().to_str().unwrap();
        if name == "initial" {
            std::fs::write(cwd.join("scan-started"), []).unwrap();
            return std::future::pending().await;
        }
        ion_harness::FileMatches {
            paths: vec![format!("{name}-workspace.txt")],
            limited: false,
        }
    }

    async fn models(&self) -> Result<ion_ui::ModelCatalog, String> {
        Ok(vec![
            row("workflow/switch-model"),
            PickerRow {
                available: false,
                ..row("other/unavailable")
            },
        ]
        .into())
    }

    async fn model(&self, id: &str) -> Result<ModelRoute, String> {
        let name = id.strip_prefix("workflow/").ok_or("unexpected provider")?;
        Ok((self.provider.clone(), model(name)))
    }

    fn ui_prefs(&self) -> UiPrefs {
        UiPrefs {
            group_tools: false,
            ..UiPrefs::default()
        }
    }

    fn save_ui_prefs(&self, _before: UiPrefs, prefs: UiPrefs) -> Result<(), String> {
        self.saves.borrow_mut().push(prefs);
        Ok(())
    }

    async fn sessions(&self, cwd: Option<PathBuf>) -> Result<ion_ui::SessionRows, String> {
        let all = cwd.is_none();
        self.scopes.borrow_mut().push(cwd.clone());
        let option = |path: PathBuf, label: &str| PickerRow {
            id: SessionTarget {
                path,
                id: self.saved_id.clone(),
                rev: self.saved_rev,
                digest: [0; 32],
                named: false,
                workspace: cwd.as_ref().map(|p| p.display().to_string()),
            },
            label: label.into(),
            available: true,
        };
        let mut rows = vec![option(self.saved.into(), "saved-context")];
        if all {
            rows.push(option(
                self.saved.with_file_name("other.db"),
                "other-folder",
            ));
        }
        Ok(Box::new(rows.into_iter()))
    }

    async fn open(
        &self,
        _: &Session,
        id: Option<&SessionTarget>,
    ) -> Result<ion_ui::Task<Self>, String> {
        self.opens.borrow_mut().push(id.map(|t| t.id.0.clone()));
        let rt = runtime(
            self.provider.clone(),
            if id.is_some() { "saved" } else { "fresh" },
            self.saved.parent().unwrap(),
        );
        let session = match id {
            Some(target) if target.path == self.saved && target.id == self.saved_id => {
                rt.open_existing(self.saved).await
            }
            None => rt.open_memory().await,
            _ => return Err("unexpected session".into()),
        };
        session
            .map(|session| ion_ui::Task::new(session, *self))
            .map_err(|err| err.to_string())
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
    let saved = dir.canonicalize().unwrap().join("saved.db");
    let rt = runtime(provider.clone(), "initial", dir);
    let session = rt.open_memory().await.unwrap();
    session.prompt("SEED_INITIAL").await.unwrap();
    let s = rt.open_or_create(&saved).await.unwrap();
    s.prompt("SEED_SAVED").await.unwrap();
    let saved_id = s.id().clone();
    let saved_rev = s.status().await.unwrap().0;
    s.close().await.unwrap();

    let host = Host {
        provider: provider.clone(),
        saved: &saved,
        saved_id: saved_id.clone(),
        saved_rev,
        opens: RefCell::default(),
        scans: RefCell::default(),
        saves: RefCell::default(),
        scopes: RefCell::default(),
    };
    let mut task = ion_ui::Task::new(session, &host);
    run_terminal_with_host(&mut task, Mode::Inline, TerminalStart::default())
        .await
        .unwrap();
    assert_eq!(task.session.id(), &saved_id);
    let history = task.session.history().unwrap();
    // Draining cannot downgrade the stop requested by the host on quit.
    task.close(CloseMode::Drain).await.unwrap();
    assert_eq!(host.opens.into_inner(), [None, Some(saved_id.0)]);
    let prefs = UiPrefs {
        group_tools: false,
        inline_diffs: true,
        ..UiPrefs::default()
    };
    assert_eq!(
        host.saves.into_inner(),
        [
            prefs,
            UiPrefs {
                show_tokens: true,
                ..prefs
            }
        ]
    );
    let dir = dir.canonicalize().unwrap();
    assert_eq!(
        host.scopes.into_inner(),
        [Some(dir.join("fresh")), None, Some(dir.join("saved"))]
    );
    assert_eq!(
        host.scans.into_inner(),
        [dir.join("initial"), dir.join("fresh"), dir.join("saved")]
    );
    assert!(history.unfinished_turn().unwrap().is_none());
    let journal = history.page(ion_session::Seq(0), 64).unwrap();
    assert!(journal.iter().any(|r| matches!(
        r.entry,
        ion_session::Entry::TurnEnded {
            outcome: ion_session::TurnOutcome::Stopped,
            ..
        }
    )));
    assert_eq!(provider.0.requests().len(), 2);
    println!("ION_FIXTURE_OK");
}

#[test]
fn slash_workflow_uses_live_pickers_and_quits_during_a_turn() {
    let mut pty = Pty::open("workflow");
    pty.wait_for("workflow/initial");
    pty.send("/settings\r");
    pty.wait_for("Settings (1/");
    pty.send("diffs");
    pty.wait_visible("Show edit and write previews.");
    pty.send("\r");
    pty.wait_for("\x1b[?2026l");
    pty.send("\x1b");
    pty.wait_visible("Type to filter");
    pty.send("\x1b[27u");
    pty.wait_for("\x1b[?2026l");
    pty.send("@old");
    pty.wait_visible("@old");
    // A painted draft doesn't mean discovery has been polled. Exercise
    // cancellation of an in-flight scan, not cancellation before it starts.
    let started = pty.home.path().join("initial/scan-started");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !started.exists() {
        assert!(Instant::now() < deadline, "initial scan did not start");
        thread::sleep(Duration::from_millis(5));
    }
    pty.send("\x03");
    pty.wait_visible("Draft cleared · Ctrl+- to undo");
    pty.send("/recover\r");
    pty.wait_visible("turn to recover");
    pty.send("/help\r");
    pty.wait_for("Shortcuts and commands");
    pty.send("compact");
    pty.wait_for("/compact");
    pty.send("\x03/compact keep the seed\r");
    pty.wait_for("Compacting context");
    pty.send("after compact\x1b[13;3u");
    pty.wait_visible("1 queued");
    pty.send("\x1b");
    pty.wait_visible("prompt restored");
    pty.wait_idle();
    pty.send("\x03");
    pty.wait_visible("Draft cleared · Ctrl+- to undo");
    pty.send("/m");
    pty.wait_for("Choose a model (Ctrl+L)");
    pty.send("\t\r");
    pty.wait_for("switch-model");
    pty.wait_for("unavailable");
    pty.wait_for("\x1b[?2026l");
    pty.send("\r");
    pty.wait_for("workflow/switch-model");
    pty.send("\x10");
    pty.wait_visible("No other model available");
    pty.send("\x0c");
    pty.wait_for("switch-model");
    pty.wait_for("\x1b[?2026l");
    pty.send("\x1b[27u/thinking high\r");
    pty.wait_for("high");
    pty.wait_for("\x1b[?2026l");
    pty.send("\x1b[Z");
    pty.wait_visible("Shift+Tab cycle");
    pty.send("\x1b[Z");
    pty.wait_visible("Thinking level: xhigh");
    pty.send("/thinking\r");
    pty.wait_visible("Thinking (7/7)");
    pty.send("\x1b[A");
    pty.wait_visible("› high");
    pty.send("\r");
    pty.wait_visible("Thinking level: high");
    pty.send("/settings\r");
    pty.wait_for("Settings (1/");
    pty.send("tokens");
    pty.wait_visible("Show total input and output tokens");
    pty.send("\x1b[C");
    pty.wait_for("\x1b[?2026l");
    pty.send("\x03");
    pty.wait_for("\x1b[?25h");
    pty.send("/new\r");
    pty.wait_visible("Discard memory-only conversation?");
    pty.send("\x1b[B\r");
    pty.wait_for("workflow/fresh");
    pty.send("@fr");
    pty.wait_for("fresh-workspace.txt");
    pty.send("\x03/resume\r");
    pty.wait_for("Sessions · folder");
    pty.wait_for("saved-context");
    pty.send("\t");
    pty.wait_for("other-folder");
    pty.wait_for("\x1b[?2026l");
    pty.send("\r");
    pty.wait_for("SEED_SAVED");
    pty.wait_for("workflow/saved");
    pty.send("@sa");
    pty.wait_for("saved-workspace.txt");
    pty.send("\x03BLOCKPROMPT\r");
    pty.wait_for("Working");
    pty.send("/resume\r");
    pty.wait_for("saved-context");
    pty.wait_for("\x1b[?2026l");
    pty.send("\r");
    pty.wait_for("\x1b[?2026l");
    pty.send("/foo\r");
    pty.wait_for("Type /help for commands.");
    pty.send("\x15/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}
