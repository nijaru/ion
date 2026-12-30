use std::{
    cell::Cell,
    path::{Path, PathBuf},
    time::Instant,
};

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
    app.session.snapshot.settings = Some(SessionSettings {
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
        peer_id: None,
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
    app.ui
        .composer
        .replace(0..app.ui.composer.text().len(), text);
    app.update_complete();
}

#[tokio::test]
async fn stop_during_settlement_withdraws_a_still_expanding_skill() {
    for (submit, retry) in [
        (Key::AltEnter, false),
        (Key::Enter, false),
        (Key::Enter, true),
    ] {
        for stop in [false, true] {
            let host = Host::default();
            let mut app = app();
            let mut jobs = Jobs::default();
            let turn = ion_session::TurnId(1);
            app.activate(turn);
            app.session.task_pending = true;
            let invocation = "/skill:review changes";
            draft(&mut app, invocation);
            if retry {
                app.settle(turn);
            }
            key(&mut app, submit);
            jobs.sync(&mut app, true, &host);
            host.load.notify_one();
            let (id, rows) = jobs.wait().await.unwrap();
            app.skills_loaded(id, rows);
            jobs.sync(&mut app, true, &host);
            assert!(jobs.wait().now_or_never().is_none());
            if !retry {
                app.settle(turn);
            }
            if stop {
                key(&mut app, Key::Ctrl('c'));
            }
            app.session.task_pending = false;
            host.read.notify_one();
            assert!(jobs.wait().await.is_none());
            jobs.sync(&mut app, true, &host);
            if stop {
                assert_eq!(app.ui.composer.text(), invocation);
            } else {
                assert_eq!(
                    app.next_action(),
                    Some(Action::Submit {
                        intent: if retry {
                            Intent::Start
                        } else {
                            Intent::FollowUp
                        },
                        text: "first/review: changes".into(),
                    })
                );
            }
            assert_eq!(app.next_action(), None);
        }
    }
}

#[tokio::test]
async fn late_expansion_cannot_steer_the_next_turn() {
    for retry in [false, true] {
        let host = Host::default();
        let mut app = app();
        let mut jobs = Jobs::default();
        let first = ion_session::TurnId(1);
        let second = ion_session::TurnId(2);
        app.activate(first);
        app.queue_prompt("next".into(), true);
        if retry {
            app.settle(first);
            assert!(matches!(
                app.next_action(),
                Some(Action::Submit {
                    intent: Intent::FollowUp,
                    ..
                })
            ));
        }
        draft(&mut app, "/skill:review changes");
        key(&mut app, Key::Enter);
        jobs.sync(&mut app, true, &host);
        host.load.notify_one();
        let (id, rows) = jobs.wait().await.unwrap();
        app.skills_loaded(id, rows);
        jobs.sync(&mut app, true, &host);
        assert!(jobs.wait().now_or_never().is_none());
        if retry {
            app.retry_prompt("next".into());
        } else {
            app.settle(first);
        }
        assert!(matches!(
            app.next_action(),
            Some(Action::Submit {
                intent: Intent::FollowUp,
                ..
            })
        ));
        app.admitted(second);
        host.read.notify_one();
        assert!(jobs.wait().await.is_none());
        jobs.sync(&mut app, true, &host);
        assert_eq!(app.next_action(), None);
        app.settle(second);
        assert_eq!(
            app.next_action(),
            Some(Action::Submit {
                intent: Intent::FollowUp,
                text: "first/review: changes".into()
            })
        );
    }
}

#[test]
fn tab_completes_indented_commands_arguments_and_skill_names_in_place() {
    let mut app = app();
    draft(&mut app, "  /th");
    key(&mut app, Key::Tab);
    assert_eq!(app.ui.composer.text(), "  /thinking ");
    app.sync_arguments(&Host::default());
    key(&mut app, Key::Char('h'));
    key(&mut app, Key::Tab);
    assert_eq!(app.ui.composer.text(), "  /thinking high ");

    draft(&mut app, "  /sk");
    key(&mut app, Key::Tab);
    assert_eq!(app.ui.composer.text(), "  /skill:");
    let (id, _) = app.session.complete.skill_scan(false).unwrap();
    app.skills_loaded(
        id,
        Ok(vec![SkillCommand {
            name: "review".into(),
            path: "review".into(),
        }]),
    );
    key(&mut app, Key::Tab);
    assert_eq!(app.ui.composer.text(), "  /skill:review ");
    assert_eq!(app.next_action(), None);
}

#[test]
fn fuzzy_skill_suggestions_require_tab_and_exact_names_rank_first() {
    let host = Host::default();
    let mut app = app();
    draft(&mut app, "/skill:rvw");
    let (id, _) = app.session.complete.skill_scan(false).unwrap();
    app.skills_loaded(
        id,
        Ok(["preview", "review", "review-more"]
            .map(|name| SkillCommand {
                name: name.into(),
                path: name.into(),
            })
            .into()),
    );
    assert_eq!(app.session.complete.len(), 3);
    key(&mut app, Key::Enter);
    Jobs::default().sync(&mut app, true, &host);
    assert_eq!(app.ui.composer.text(), "/skill:rvw");
    assert!(app.ui.status.as_deref().unwrap().contains("Unknown skill"));
    assert_eq!(host.reads.get(), 0);
    assert_eq!(app.next_action(), None);
    for query in ["rvw", "rev", "review"] {
        draft(&mut app, &format!("/skill:{query}"));
        key(&mut app, Key::Tab);
        assert_eq!(app.ui.composer.text(), "/skill:review ");
    }
}

#[tokio::test]
async fn enter_uses_the_typed_name_and_keeps_failed_drafts() {
    let host = Host::default();
    let mut app = app();
    let mut jobs = Jobs::default();
    draft(&mut app, "/skill:rev");
    key(&mut app, Key::Enter);
    jobs.sync(&mut app, true, &host);
    host.load.notify_one();
    let (id, rows) = jobs.wait().now_or_never().unwrap().unwrap();
    app.skills_loaded(id, rows);
    jobs.sync(&mut app, true, &host);
    assert_eq!(app.ui.composer.text(), "/skill:rev");
    assert!(app.ui.status.as_deref().unwrap().contains("Unknown skill"));
    assert_eq!(app.next_action(), None);

    draft(&mut app, "/skill:review");
    key(&mut app, Key::Down);
    key(&mut app, Key::Tab);
    assert_eq!(app.ui.composer.text(), "/skill:review-more ");
    key(&mut app, Key::Enter);
    jobs.sync(&mut app, true, &host);
    host.read.notify_one();
    assert_eq!(
        jobs.wait().now_or_never().map(|res| res.is_none()),
        Some(true)
    );
    jobs.sync(&mut app, true, &host);
    assert_eq!(app.ui.composer.text(), "/skill:review-more ");
    assert!(
        app.ui
            .status
            .as_deref()
            .unwrap()
            .contains("manifest removed")
    );
    assert_eq!(app.next_action(), None);

    draft(&mut app, "/skill:review");
    key(&mut app, Key::Down);
    key(&mut app, Key::Enter);
    jobs.sync(&mut app, true, &host);
    host.read.notify_one();
    assert_eq!(
        jobs.wait().now_or_never().map(|res| res.is_none()),
        Some(true)
    );
    jobs.sync(&mut app, true, &host);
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
        let mut jobs = Jobs::default();
        jobs.sync(&mut app, true, &host);
        if reading {
            host.load.notify_one();
            let (id, rows) = jobs.wait().now_or_never().unwrap().unwrap();
            app.skills_loaded(id, rows);
            jobs.sync(&mut app, true, &host);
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

        jobs.sync(&mut app, true, &host);
        host.load.notify_one();
        host.read.notify_one();
        assert!(jobs.wait().now_or_never().is_none());
        assert_eq!(app.next_action(), None);
        assert_eq!(app.ui.composer.text(), "/skill:review task");
    }
}

#[tokio::test]
async fn a_newer_edit_and_enter_discard_pending_or_ready_expansion() {
    for ready in [false, true] {
        let host = Host::default();
        let mut app = app();
        let mut jobs = Jobs::default();
        draft(&mut app, "/skill:review old");
        key(&mut app, Key::Enter);
        jobs.sync(&mut app, true, &host);
        host.load.notify_one();
        let (id, rows) = jobs.wait().now_or_never().unwrap().unwrap();
        app.skills_loaded(id, rows);
        jobs.sync(&mut app, true, &host);
        assert!(jobs.wait().now_or_never().is_none());
        assert_eq!(host.reads.get(), 1);
        if ready {
            host.read.notify_one();
            assert_eq!(
                jobs.wait().now_or_never().map(|res| res.is_none()),
                Some(true)
            );
            jobs.sync(&mut app, false, &host);
            assert_eq!(app.ui.composer.text(), "/skill:review old");
            assert_eq!(app.next_action(), None);
        }
        key(&mut app, Key::Char('!'));
        key(&mut app, Key::Ctrl('-'));
        jobs.sync(&mut app, true, &host);
        assert_eq!(app.ui.composer.text(), "/skill:review old");
        assert_eq!(app.next_action(), None);

        draft(&mut app, "new prompt");
        key(&mut app, Key::Enter);
        jobs.sync(&mut app, true, &host);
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
    let mut jobs = Jobs::default();
    draft(&mut app, "/skill:review");
    jobs.sync(&mut app, true, &host);
    host.load.notify_one();
    let (old, rows) = jobs.wait().now_or_never().unwrap().unwrap();
    app.skills_loaded(old, rows.clone());
    assert_eq!(
        app.session
            .complete
            .skill("review")
            .unwrap()
            .unwrap()
            .unwrap()
            .path,
        Path::new("first/review")
    );
    key(&mut app, Key::Enter);
    jobs.sync(&mut app, true, &host);
    assert!(jobs.wait().now_or_never().is_none());

    app.session.snapshot.settings.as_mut().unwrap().cwd = "second".into();
    app.update_complete();
    assert!(app.session.complete.skill("review").is_none());
    app.skills_loaded(old, rows);
    assert!(app.session.complete.skill("review").is_none());
    jobs.sync(&mut app, true, &host);
    host.load.notify_one();
    host.read.notify_one();
    let (new, rows) = jobs.wait().now_or_never().unwrap().unwrap();
    assert_ne!(new, old);
    app.skills_loaded(new, rows);
    jobs.sync(&mut app, true, &host);
    assert!(jobs.wait().now_or_never().is_none());
    assert_eq!(app.next_action(), None);
    assert_eq!(
        app.session
            .complete
            .skill("review")
            .unwrap()
            .unwrap()
            .unwrap()
            .path,
        Path::new("second/review")
    );
}
