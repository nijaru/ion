use std::{cell::Cell, path::Path, time::Instant};

use futures_util::FutureExt;
use ion_agent::SessionSettings;
use tokio::sync::Notify;

use super::*;
use crate::{Action, Intent, Key, ShadowDiff, TermEvent};

#[derive(Default)]
struct Host {
    load: Notify,
    read: Notify,
    reads: Cell<usize>,
}

impl TuiHost for Host {
    async fn discover_skills(&self, cwd: PathBuf) -> Rows {
        self.load.notified().await;
        Ok(["review", "review-more"]
            .map(|name| SkillCommand {
                name: name.into(),
                path: cwd.join(name),
            })
            .into())
    }

    async fn expand_skill(&self, skill: SkillCommand, args: String) -> Read {
        self.reads.set(self.reads.get() + 1);
        self.read.notified().await;
        match skill.name.as_str() {
            "review" => Ok(format!("{}: {args}", skill.path.display())),
            _ => Err("manifest removed".into()),
        }
    }
}

fn app() -> TuiApp {
    let mut app = TuiApp::new(80, 24);
    app.session.settings = Some(SessionSettings {
        model: ion_ai::ModelRef {
            model: ion_ai::ModelId("model".into()),
            provider: ion_ai::ProviderId("test".into()),
        },
        effort: None,
        cwd: "first".into(),
        context_window: None,
        context_tokens: None,
        auto_compact: false,
        model_available: true,
        quota: None,
        compaction_model: None,
        compaction_available: true,
    });
    app.update_complete();
    app
}

fn key(app: &mut TuiApp, key: Key) {
    app.step(TermEvent::Key(key), None).unwrap();
}

fn draft(app: &mut TuiApp, text: &str) {
    app.composer.replace(0..app.composer.text().len(), text);
    app.update_complete();
}

#[tokio::test]
async fn enter_uses_the_typed_name_and_keeps_failed_drafts() {
    let host = Host::default();
    let mut app = app();
    let mut jobs = Jobs::new();
    let sync = |jobs: &mut Jobs<_, _>, app: &mut TuiApp| {
        jobs.sync(
            app,
            true,
            |cwd| host.discover_skills(cwd),
            |s, a| expand(&host, s, a),
        );
    };
    draft(&mut app, "/skill:rev");
    key(&mut app, Key::Enter);
    sync(&mut jobs, &mut app);
    host.load.notify_one();
    let (id, rows) = jobs.wait().now_or_never().unwrap().unwrap();
    app.skills_loaded(id, rows);
    sync(&mut jobs, &mut app);
    assert_eq!(app.composer.text(), "/skill:rev");
    assert!(app.status.as_deref().unwrap().contains("Unknown skill"));
    assert_eq!(app.next_action(), None);

    draft(&mut app, "/skill:review");
    key(&mut app, Key::Down);
    key(&mut app, Key::Tab);
    assert_eq!(app.composer.text(), "/skill:review-more ");
    key(&mut app, Key::Enter);
    sync(&mut jobs, &mut app);
    host.read.notify_one();
    assert_eq!(
        jobs.wait().now_or_never().map(|res| res.is_none()),
        Some(true)
    );
    sync(&mut jobs, &mut app);
    assert_eq!(app.composer.text(), "/skill:review-more ");
    assert!(app.status.as_deref().unwrap().contains("manifest removed"));
    assert_eq!(app.next_action(), None);

    draft(&mut app, "/skill:review");
    key(&mut app, Key::Down);
    key(&mut app, Key::Enter);
    sync(&mut jobs, &mut app);
    host.read.notify_one();
    assert_eq!(
        jobs.wait().now_or_never().map(|res| res.is_none()),
        Some(true)
    );
    sync(&mut jobs, &mut app);
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "first/review: ".into(),
        })
    );
}

#[tokio::test]
async fn escape_and_resize_work_while_enter_waits_for_discovery_or_read() {
    for reading in [false, true] {
        let host = Host::default();
        let mut app = app();
        draft(&mut app, "/skill:review task");
        key(&mut app, Key::Enter);
        let mut jobs = Jobs::new();
        let sync = |jobs: &mut Jobs<_, _>, app: &mut TuiApp| {
            jobs.sync(
                app,
                true,
                |cwd| host.discover_skills(cwd),
                |s, a| expand(&host, s, a),
            );
        };
        sync(&mut jobs, &mut app);
        if reading {
            host.load.notify_one();
            let (id, rows) = jobs.wait().now_or_never().unwrap().unwrap();
            app.skills_loaded(id, rows);
            sync(&mut jobs, &mut app);
        }
        assert!(jobs.wait().now_or_never().is_none());
        assert_eq!(host.reads.get(), usize::from(reading));
        let mut out = ShadowDiff::new(Vec::new());
        let now = Instant::now();
        assert!(app.render(now, &mut out).unwrap().is_some());
        key(&mut app, Key::Escape);
        app.step(TermEvent::Resize(72, 20), None).unwrap();
        assert!(app.render(now, &mut out).unwrap().is_some());
        let frame = out.shadow().unwrap();
        assert_eq!(frame.size(), (72, 20));
        let screen: String = frame.cells().iter().map(|c| c.ch).collect();
        assert!(screen.contains("/skill:review task"));
        assert!(screen.contains("Skill invocation cancelled"));

        sync(&mut jobs, &mut app);
        host.load.notify_one();
        host.read.notify_one();
        assert!(jobs.wait().now_or_never().is_none());
        assert_eq!(app.next_action(), None);
        assert_eq!(app.composer.text(), "/skill:review task");
    }
}

#[tokio::test]
async fn a_newer_edit_and_enter_discard_pending_or_ready_expansion() {
    for ready in [false, true] {
        let host = Host::default();
        let mut app = app();
        let mut jobs = Jobs::new();
        let sync = |jobs: &mut Jobs<_, _>, app: &mut TuiApp, input_empty| {
            jobs.sync(
                app,
                input_empty,
                |cwd| host.discover_skills(cwd),
                |s, a| expand(&host, s, a),
            );
        };
        draft(&mut app, "/skill:review old");
        key(&mut app, Key::Enter);
        sync(&mut jobs, &mut app, true);
        host.load.notify_one();
        let (id, rows) = jobs.wait().now_or_never().unwrap().unwrap();
        app.skills_loaded(id, rows);
        sync(&mut jobs, &mut app, true);
        assert!(jobs.wait().now_or_never().is_none());
        assert_eq!(host.reads.get(), 1);
        if ready {
            host.read.notify_one();
            assert_eq!(
                jobs.wait().now_or_never().map(|res| res.is_none()),
                Some(true)
            );
            sync(&mut jobs, &mut app, false);
            assert_eq!(app.composer.text(), "/skill:review old");
            assert_eq!(app.next_action(), None);
        }
        key(&mut app, Key::Char('!'));
        key(&mut app, Key::Ctrl('-'));
        sync(&mut jobs, &mut app, true);
        assert_eq!(app.composer.text(), "/skill:review old");
        assert_eq!(app.next_action(), None);

        draft(&mut app, "new prompt");
        key(&mut app, Key::Enter);
        sync(&mut jobs, &mut app, true);
        host.read.notify_one();
        assert!(jobs.wait().now_or_never().is_none());
        assert_eq!(
            app.next_action(),
            Some(Action::Submit {
                intent: Intent::Start,
                text: "new prompt".into(),
            })
        );
        assert_eq!(app.next_action(), None);
    }
}

#[tokio::test]
async fn changing_cwd_invalidates_cached_skills_and_old_scan_results() {
    let host = Host::default();
    let mut app = app();
    let mut jobs = Jobs::new();
    let sync = |jobs: &mut Jobs<_, _>, app: &mut TuiApp| {
        jobs.sync(
            app,
            true,
            |cwd| host.discover_skills(cwd),
            |s, a| expand(&host, s, a),
        );
    };
    draft(&mut app, "/skill:review");
    sync(&mut jobs, &mut app);
    host.load.notify_one();
    let (old, rows) = jobs.wait().now_or_never().unwrap().unwrap();
    app.skills_loaded(old, rows.clone());
    assert_eq!(
        app.complete.skill("review").unwrap().unwrap().unwrap().path,
        Path::new("first/review")
    );
    key(&mut app, Key::Enter);
    sync(&mut jobs, &mut app);
    assert!(jobs.wait().now_or_never().is_none());

    app.session.settings.as_mut().unwrap().cwd = "second".into();
    app.update_complete();
    assert!(app.complete.skill("review").is_none());
    app.skills_loaded(old, rows);
    assert!(app.complete.skill("review").is_none());
    sync(&mut jobs, &mut app);
    host.load.notify_one();
    host.read.notify_one();
    let (new, rows) = jobs.wait().now_or_never().unwrap().unwrap();
    assert_ne!(new, old);
    app.skills_loaded(new, rows);
    sync(&mut jobs, &mut app);
    assert!(jobs.wait().now_or_never().is_none());
    assert_eq!(app.next_action(), None);
    assert_eq!(
        app.complete.skill("review").unwrap().unwrap().unwrap().path,
        Path::new("second/review")
    );
}
