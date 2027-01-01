use super::*;
use crate::{Intent, app::turns::Stop};
use commands::completed;
use ion_agent::{ModelId, ModelRef, ProviderId, Response, Runtime, ScriptedProvider, StopReason};
use ion_ai::{ContentPart, Message, Role};
use ion_session::{MachineError, TurnId};

#[tokio::test]
async fn replacing_a_read_drops_only_the_superseded_request() {
    use futures_util::FutureExt;
    use tokio::sync::oneshot;

    let mut job = super::super::Job::default();
    let (old, first) = oneshot::channel();
    job.sync_with(Some((1, first)), |rx| rx);
    // An input event wins the select. The same request must keep its progress.
    assert!(job.wait().now_or_never().is_none());
    let (duplicate, retry) = oneshot::channel();
    job.sync_with(Some((1, retry)), |rx| rx);
    assert!(duplicate.is_closed());
    assert!(!old.is_closed());

    // Even a completed but unobserved result loses to a new query.
    old.send("old").unwrap();
    let (new, next) = oneshot::channel();
    job.sync_with(Some((2, next)), |rx| rx);
    new.send("new").unwrap();
    assert_eq!(job.wait().await, (2, Ok("new")));
    assert!(job.wait().now_or_never().is_none());
}

#[tokio::test]
async fn closing_releases_writer_before_host_cleanup_and_reports_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    let rt = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    struct Host(std::path::PathBuf);
    impl TuiHost for Host {
        async fn close_resources(self) -> Result<(), String> {
            // Resources must outlive the actor's custody.
            ion_session::SqliteJournal::open_existing(&self.0).unwrap();
            Err(format!("fixture cleanup {}", self.0.display()))
        }
    }
    let task = Task::new(rt.open_new(&path).await.unwrap(), Host(path.clone()));
    let err = task.close(ion_agent::CloseMode::Drain).await.unwrap_err();
    assert!(err.to_string().contains("fixture cleanup"));
}

#[tokio::test]
async fn a_failed_run_still_reports_its_receipt_at_shutdown() {
    let rt = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let mut task = Task::new(rt.open_memory().await.unwrap(), ());
    let run = task
        .session
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Text("fail".into())],
        })
        .await
        .unwrap();
    task.waits.run = Some(run);
    let err = task.close(ion_agent::CloseMode::Drain).await.unwrap_err();
    assert!(
        err.to_string().contains("scripted provider exhausted"),
        "{err}"
    );
}

async fn host_action<H: TuiHost>(
    session: &Session,
    host: &H,
    app: &mut TuiApp,
    action: Action,
) -> Outcome<H> {
    View {
        session,
        host,
        waits: &mut Waits::default(),
    }
    .change(app, action, false)
    .await
}

#[tokio::test]
async fn pending_admission_defers_target_changes_and_both_refusals_require_review() {
    let session = test_session().await;
    let view = View {
        session: &session,
        host: &(),
        waits: &mut Waits::default(),
    };
    for action in [
        Action::Navigate(crate::Navigation::Open(None)),
        Action::CycleModel { backward: false },
    ] {
        let mut app = TuiApp::new(80, 24);
        let before = app.ui_prefs();
        app.session.actions.push_back(action);
        let pending = CancellationToken::new();
        assert!(matches!(
            view.next(&mut app, before, Some(&pending), false).await,
            Outcome::Idle
        ));
        assert!(app.holds_draft());
        assert!(matches!(
            view.next(&mut app, before, None, false).await,
            Outcome::Review
        ));
        assert!(app.session.warning.is_some());
        assert!(!app.holds_draft());
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn model_action_refreshes_limits_and_prices_without_resetting_totals() {
    use crate::{ModelMeta, ModelPricing};
    use ion_ai::Usage;
    use ion_harness::routes::ModelRoute;
    use std::sync::Arc;

    struct Host;
    impl TuiHost for Host {
        async fn model(&self, id: &str) -> Result<ModelRoute, String> {
            Ok((
                Arc::new(ScriptedProvider::new([])),
                ModelRef {
                    provider: ProviderId("test".into()),
                    model: ModelId(id.into()),
                },
            ))
        }

        fn model_meta(&self, model: &ModelRef) -> ModelMeta {
            if model.model.0 == "priced" {
                ModelMeta {
                    context_window: Some(262_144),
                    pricing: Some(ModelPricing::default()),
                    default_effort: Some(ion_ai::Effort::High),
                    ..Default::default()
                }
            } else {
                ModelMeta::default()
            }
        }
    }
    let model = ModelRef {
        provider: ProviderId("test".into()),
        model: ModelId("unknown".into()),
    };
    let rt = Runtime::builder(ScriptedProvider::new([]), model)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let mut app = TuiApp::new(100, 24);
    app.session.snapshot = Snapshot::read(&s, &Host).await.unwrap();
    app.session.usage.ttft = Some(std::time::Duration::from_millis(100));
    app.session.usage.tps = Some(15.0);
    app.session.usage.totals = Usage {
        input: 42,
        ..Default::default()
    };
    host_action(
        &s,
        &Host,
        &mut app,
        Action::Model {
            id: "priced".into(),
            owner: crate::ExpectedOwner::Native,
            options: crate::ModelOptions {
                fast: Some(false),
                effort: crate::EffortChoice::Saved,
                save: crate::ModelSave::Remember,
            },
        },
    )
    .await;
    assert_eq!(app.ui.status.as_deref(), Some("Model: priced"));
    assert!(app.session.usage.ttft.is_none() && app.session.usage.tps.is_none());
    assert_eq!(s.settings().await.unwrap().context_window, Some(262_144));
    assert_eq!(
        s.settings().await.unwrap().effort,
        Some(ion_ai::Effort::High)
    );
    app.ui.status_options.show_tokens = true;
    let line = |app: &TuiApp| {
        app.session
            .snapshot
            .lines(100, 24, &app.session.usage, app.ui.status_options, 0)[0]
            .text()
    };
    let row = line(&app);
    assert!(row.contains("0.0%/262k") && row.contains("↑42 ↓0"));
    assert!(!row.contains('$'));
    assert!(row.ends_with("priced · high"));
    host_action(
        &s,
        &Host,
        &mut app,
        Action::Model {
            id: "unknown".into(),
            owner: crate::ExpectedOwner::Native,
            options: crate::ModelOptions {
                fast: Some(false),
                effort: crate::EffortChoice::Saved,
                save: crate::ModelSave::Remember,
            },
        },
    )
    .await;
    assert_eq!(s.settings().await.unwrap().context_window, None);
    let row = line(&app);
    assert!(row.contains("↑42 ↓0"));
    assert!(!row.contains('$'));
    s.close().await.unwrap();
}

#[tokio::test]
async fn accepted_model_with_a_save_warning_is_not_a_rejected_target() {
    struct Host;
    impl TuiHost for Host {
        async fn switch_model(
            &self,
            session: &Session,
            target: &crate::Destination,
        ) -> Result<crate::ProfileChange, String> {
            let mut model = session.settings().await.unwrap().model;
            model.model = ModelId(target.id.clone());
            session
                .set_model(
                    std::sync::Arc::new(ScriptedProvider::new([])),
                    model,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
            Ok(crate::ProfileChange {
                meta: Default::default(),
                warnings: vec!["preferences not saved".into()],
            })
        }
    }
    let session = test_session().await;
    let mut app = TuiApp::new(80, 24);
    let action = Action::Model {
        id: "new".into(),
        owner: crate::ExpectedOwner::Native,
        options: crate::ModelOptions {
            effort: crate::EffortChoice::Saved,
            fast: None,
            save: crate::ModelSave::Remember,
        },
    };
    assert!(matches!(
        host_action(&session, &Host, &mut app, action).await,
        Outcome::Handled
    ));
    assert_eq!(app.session.snapshot.settings.unwrap().model.model.0, "new");
    assert_eq!(
        app.session.warning.as_deref(),
        Some("Switched to new, but preferences not saved")
    );
    session.close().await.unwrap();
}

async fn test_session() -> Session {
    Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("lab".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap()
}

#[tokio::test]
async fn thinking_save_retry_replaces_the_failure_with_the_saved_default() {
    use crate::Key;
    struct Host(std::cell::Cell<bool>);
    impl TuiHost for Host {
        async fn save_model_effort(
            &self,
            _: &Session,
            _: &ModelRef,
            _: Option<ion_ai::Effort>,
        ) -> Result<(), String> {
            if self.0.replace(true) {
                Ok(())
            } else {
                Err("save failed".into())
            }
        }
    }
    let session = test_session().await;
    let host = Host(std::cell::Cell::new(false));
    let mut app = TuiApp::new(80, 24);
    app.session.snapshot.settings = Some(session.settings().await.unwrap());
    app.key(Key::ShiftTab);
    app.key(Key::Down);
    let mut out = ShadowDiff::new(Vec::new());
    for warning in [Some("save failed"), None] {
        app.render(Instant::now(), &mut out).unwrap();
        app.key(Key::Ctrl('s'));
        let action = app.next_action().unwrap();
        host_action(&session, &host, &mut app, action).await;
        assert_eq!(
            app.session.menu.as_ref().unwrap().warning.as_deref(),
            warning
        );
    }
    assert_eq!(
        app.session.snapshot.meta.default_effort,
        Some(ion_ai::Effort::Off)
    );
    assert_eq!(session.settings().await.unwrap().effort, None);
    session.close().await.unwrap();
}

#[tokio::test]
async fn speed_saves_only_the_default_and_selects_only_the_live_tier() {
    use crate::Key;
    struct Host;
    impl TuiHost for Host {
        async fn save_model_speed(
            &self,
            _: &Session,
            model: &ModelRef,
            fast: bool,
        ) -> Result<(), String> {
            assert_eq!(model.model.0, "test");
            assert!(fast);
            Ok(())
        }
    }
    let session = test_session().await;
    let mut app = TuiApp::new(80, 24);
    app.session.snapshot.settings = Some(session.settings().await.unwrap());
    app.ui.composer.insert("/speed");
    app.submit_command(false);
    assert!(app.session.menu.is_none());
    assert!(
        app.ui
            .status
            .as_deref()
            .unwrap()
            .contains("does not support speed tiers")
    );
    app.session.snapshot.meta.default_fast = Some(false);
    app.session.snapshot.meta.default_effort = Some(ion_ai::Effort::Low);
    app.ui.composer.insert("/speed");
    app.submit_command(false);
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.picker.len(), 2);
    assert!(
        menu.picker
            .selected()
            .unwrap()
            .label
            .starts_with("standard")
    );
    assert!(menu.picker.rows()[1].label.contains("increased usage"));
    app.key(Key::Down);
    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    app.key(Key::Ctrl('s'));
    let action = app.next_action().unwrap();
    assert_eq!(action, Action::SaveSpeed(true));
    host_action(&session, &Host, &mut app, action).await;
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.active.as_ref(), Some(&menu.picker.rows()[0].id));
    assert!(menu.picker.rows()[1].label.ends_with("default"));
    assert!(!app.session.snapshot.meta.fast);
    app.render(Instant::now(), &mut out).unwrap();
    app.key(Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(Action::Model {
            id: "lab/test".into(),
            owner: crate::ExpectedOwner::Native,
            options: crate::ModelOptions {
                effort: crate::EffortChoice::Exact(None),
                fast: Some(true),
                save: crate::ModelSave::Temporary,
            }
        })
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn resume_checks_host_policy_before_mounting_the_picker() {
    struct Disabled;
    impl TuiHost for Disabled {
        fn require_saved_sessions(&self) -> Result<(), String> {
            Err("/resume cannot be used with --no-session".into())
        }
    }
    let session = test_session().await;
    let mut app = TuiApp::new(48, 12);
    app.session.snapshot = Snapshot::read(&session, &Disabled).await.unwrap();
    app.ui.composer.insert("/resume");
    app.step(crate::TermEvent::Key(crate::Key::Enter), None)
        .unwrap();
    assert_eq!(app.ui.status, Disabled.require_saved_sessions().err());
    assert!(app.session.menu.is_none());
    assert!(app.sessions_request().is_none());
    assert_eq!(app.next_action(), None);
    session.close().await.unwrap();
}

#[tokio::test]
async fn failed_picker_jobs_keep_filter_input_but_startup_failure_exits() {
    use crate::{Key, TermEvent};
    struct Host;
    impl TuiHost for Host {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            Err("no catalog".into())
        }
        async fn sessions(
            &self,
            _: Option<std::path::PathBuf>,
        ) -> Result<crate::SessionRows, String> {
            Err("no archive".into())
        }
    }
    let session = test_session().await;
    for (command, error) in [
        ("/model", "Could not load models"),
        ("/resume", "Could not load sessions"),
        ("/tree", "Could not load the session tree"),
    ] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert(command);
        app.step(TermEvent::Key(Key::Enter), None).unwrap();
        let mut jobs = discovery::Jobs::default();
        jobs.sync(&mut app, &Host, &session);
        // A memory-only session fails tree discovery synchronously.
        if command != "/tree" {
            jobs.wait(&mut app, &Host, &session, false).await.unwrap();
        }
        assert!(
            app.models_request().is_none()
                && app.sessions_request().is_none()
                && app.tree_request().is_none()
        );
        let mut out = ShadowDiff::new(Vec::new());
        for key in [Key::Char('x'), Key::Enter] {
            app.step(TermEvent::Key(key), None).unwrap();
            app.render(Instant::now(), &mut out).unwrap();
            let screen: String = out.shadow().unwrap().cells().iter().map(|c| c.ch).collect();
            assert!(screen.contains(error), "{screen}");
        }
        assert_eq!(app.next_action(), None);
        assert!(app.composer().text().is_empty());
        assert_eq!(app.session.menu.as_ref().unwrap().query, "x");
        app.step(TermEvent::Key(Key::Ctrl('c')), None).unwrap();
        assert!(app.session.menu.is_none());
    }
    let mut app = TuiApp::new(80, 24);
    app.start_sessions();
    let mut jobs = discovery::Jobs::default();
    jobs.sync(&mut app, &Host, &session);
    let err = jobs
        .wait(&mut app, &Host, &session, true)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("Could not load sessions: no archive")
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn model_catalog_jobs_retire_stale_reads_and_refresh_after_the_cache() {
    use futures_util::FutureExt;
    use std::cell::Cell;

    struct Host(Cell<usize>);
    impl TuiHost for Host {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            let n = self.0.get();
            self.0.set(n + 1);
            let id = match n {
                0 => return std::future::pending().await,
                1 => "lab/cached",
                2 => "lab/refreshed",
                _ => panic!("redundant snapshot"),
            };
            Ok(vec![crate::PickerRow {
                id: id.into(),
                label: id.into(),
                available: true,
            }]
            .into())
        }

        async fn discover_models(&self, provider: Option<String>) -> Result<(), String> {
            assert_eq!(provider.as_deref(), Some("lab"));
            assert_eq!(self.0.get(), 2);
            Err("partial discovery".into())
        }
    }

    let session = test_session().await;
    let host = Host(Cell::new(0));
    let mut app = TuiApp::new(80, 24);
    let mut jobs = discovery::Jobs::default();
    app.start_models("old");
    jobs.sync(&mut app, &host, &session);
    assert!(
        jobs.wait(&mut app, &host, &session, false)
            .now_or_never()
            .is_none()
    );
    app.start_models("lab/");
    for expected in ["lab/cached", "lab/refreshed"] {
        jobs.sync(&mut app, &host, &session);
        jobs.wait(&mut app, &host, &session, false)
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(
            app.session.menu.as_ref().unwrap().all_rows[0].label,
            expected
        );
    }
    assert_eq!(app.models_request(), None);
    assert_eq!(
        app.session.menu.as_ref().unwrap().warning.as_deref(),
        Some("partial discovery")
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn explicit_model_lookup_crosses_the_picker_scope_but_offline_does_not_select() {
    use crate::PickerRow;
    use ion_ai::{ModelId, ModelRef, ProviderId};
    use ion_harness::routes::ModelRoute;
    use std::sync::Arc;

    struct Host;
    impl TuiHost for Host {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            Ok([
                ("local/inside", true),
                ("local/outside", true),
                ("local/offline", false),
            ]
            .map(|(id, available)| PickerRow {
                id: id.into(),
                label: id.into(),
                available,
            })
            .to_vec()
            .into())
        }

        async fn model(&self, id: &str) -> Result<ModelRoute, String> {
            Ok((
                Arc::new(ScriptedProvider::new([])),
                ModelRef {
                    provider: ProviderId(id.split_once('/').map_or("local", |(p, _)| p).into()),
                    model: ModelId(id.split_once('/').map_or(id, |(_, m)| m).into()),
                },
            ))
        }
    }

    let rt = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("local".into()),
            model: ModelId("inside".into()),
        },
    )
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    let mut app = TuiApp::new(100, 24);
    app.session.snapshot = Snapshot::read(&s, &Host).await.unwrap();
    // A cancelled options screen must not authorize or veto the next lookup
    // of the same ID. The fresh catalog now routes this model natively.
    let mut old = Host.models().await.unwrap();
    old.agents.insert("local".into());
    old.agent_owners.insert("local".into(), "old-peer".into());
    old.facts.insert(
        "local/outside".into(),
        crate::ModelFacts {
            controls: Some(crate::ModelMeta::default()),
            ..Default::default()
        },
    );
    old.rows.retain(|r| r.id == "local/outside");
    app.start_models("");
    app.model_rows(&Host, app.models_request().unwrap(), Ok(old), Some(Ok(())));
    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    app.key(crate::Key::Right);
    app.render(Instant::now(), &mut out).unwrap();
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Thinking
    ));
    app.key(crate::Key::Escape);
    app.render(Instant::now(), &mut out).unwrap();
    app.key(crate::Key::Escape);
    assert!(app.session.menu.is_none());
    app.session.model_scope = Some(vec!["local/inside".into()]);
    host_action(
        &s,
        &Host,
        &mut app,
        Action::FindModel("local/outside".into()),
    )
    .await;
    assert_eq!(app.ui.status.as_deref(), Some("Model: local/outside"));
    assert_eq!(s.settings().await.unwrap().model.model.0, "outside");
    assert_eq!(app.session.actions.front(), None);
    host_action(
        &s,
        &Host,
        &mut app,
        Action::FindModel("local/offline".into()),
    )
    .await;
    assert_eq!(s.settings().await.unwrap().model.model.0, "outside");
    assert!(app.session.menu.is_some());
    s.close().await.unwrap();
}

#[tokio::test]
async fn lag_during_tool_cleanup_restores_drafts_before_replay_finishes() {
    use ion_agent::{ToolError, fn_tool};
    use ion_ai::ToolSpec;
    use std::sync::Arc;
    use tokio::sync::Notify;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let tool = fn_tool(
        ToolSpec {
            name: "hold".into(),
            description: "Hold cleanup".into(),
            schema: r#"{"type":"object"}"#.parse().unwrap(),
        },
        {
            let gates = (started.clone(), release.clone());
            move |_: std::collections::HashMap<String, String>, ctx| {
                let (started, release) = gates.clone();
                async move {
                    started.notify_one();
                    ctx.cancel.cancelled().await;
                    release.notified().await;
                    Err(ToolError::Cancelled)
                }
            }
        },
    );
    let replies = (0..66).map(|_| Response {
        parts: vec![ContentPart::Text("done".into())],
        stop: StopReason::EndTurn,
        response_id: None,
        usage: None,
    });
    let call = Response {
        parts: vec![ContentPart::ToolCall {
            id: "call".into(),
            name: "hold".into(),
            args: "{}".parse().unwrap(),
            replay: None,
        }],
        stop: StopReason::ToolUse,
        response_id: None,
        usage: None,
    };
    let session = Runtime::builder(
        ScriptedProvider::new(replies.chain([call])),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .tools(vec![Arc::new(tool)])
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let mut observer = session.observe();
    for i in 0..66 {
        session.prompt(format!("before {i}")).await.unwrap();
    }
    // Admission can overtake detached replay. The old idle cut must not
    // settle this turn or withdraw work queued against its receipt.
    let mut app = TuiApp::new(80, 24);
    let idle = replay::Snapshot::new(&mut app, session.status_detail().await.unwrap());
    let page = replay::read(&session, idle, app.session.transcript.rev())
        .await
        .unwrap();
    let rest = replay::apply(&mut app, page, &()).unwrap();
    let run = session
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Text("start".into())],
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    app.admitted(run.turn());
    app.queue_prompt("later".into(), true);
    app.ui.composer.insert("draft");
    let page = replay::read(&session, rest, app.session.transcript.rev())
        .await
        .unwrap();
    assert!(replay::apply(&mut app, page, &()).is_none());
    assert_eq!(app.session.active, Some(run.turn()));
    assert_eq!(app.queued(), 1);
    assert!(!app.stopping());

    assert!(run.request_stop().await.unwrap());
    let notice = observer.recv().await.unwrap();
    assert!(matches!(notice, Notice::Lagged { .. }));
    app.notice(notice).unwrap();
    let (mut observer, status) = session.observe_with_status().await.unwrap();
    let mut snapshot = replay::Snapshot::new(&mut app, status);
    assert!(app.stopping());
    assert_eq!(app.session.active, Some(run.turn()));
    assert_eq!(app.ui.composer.text(), "later\n\ndraft");
    assert_eq!(app.queued(), 0);
    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    let frame: String = out.shadow().unwrap().cells().iter().map(|c| c.ch).collect();
    assert!(
        frame.contains("Stopping") && frame.contains("draft"),
        "{frame}"
    );
    release.notify_one();
    assert_eq!(
        run.wait().await.unwrap().outcome,
        ion_session::TurnOutcome::Stopped
    );
    loop {
        let page = replay::read(&session, snapshot, app.session.transcript.rev())
            .await
            .unwrap();
        let Some(next) = replay::apply(&mut app, page, &()) else {
            break;
        };
        snapshot = next;
    }
    assert!(app.stopping());
    tokio::time::timeout(Duration::from_secs(3), async {
        while app.session.active.is_some() {
            app.notice(observer.recv().await.unwrap()).unwrap();
        }
    })
    .await
    .unwrap();
    assert!(!app.stopping());
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "later\n\ndraft");
    session.close().await.unwrap();
}

#[tokio::test]
async fn lag_replays_commits_and_restores_stalled_live_text() {
    use futures_util::{StreamExt, stream};
    use ion_agent::{EventStream, StreamEvent};
    use ion_session::LiveTail;

    let responses = (0..66).map(|i| {
        let events: EventStream = Box::pin(stream::iter([Ok(StreamEvent::Done(Response {
            parts: vec![ContentPart::Text(format!("answer {i}"))],
            stop: StopReason::EndTurn,
            response_id: None,
            usage: None,
        }))]));
        Ok(events)
    });
    let stalled: EventStream = Box::pin(
        stream::iter([Ok(StreamEvent::TextDelta("stalled stream".into()))])
            .chain(stream::pending()),
    );
    let rt = Runtime::builder(
        ScriptedProvider::from_streams(responses.chain([Ok(stalled)])),
        ModelRef {
            model: ModelId("model".into()),
            provider: ProviderId("test".into()),
        },
    )
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    let mut obs = s.observe();
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("draft");
    for i in 0..66 {
        s.prompt(format!("prompt {i}")).await.unwrap();
    }
    let mut live = s.observe();
    let turn = s
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Text("stream".into())],
        })
        .await
        .unwrap()
        .turn();
    let live_rev = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(Notice::Live {
                rev,
                turn: Some(id),
                tail,
            }) = live.recv().await
            {
                assert_eq!(id, turn);
                assert_eq!(tail.text, "stalled stream");
                break rev;
            }
        }
    })
    .await
    .unwrap();
    s.steer(
        turn,
        None,
        Message {
            role: Role::User,
            parts: vec![ContentPart::Text("steer while stalled".into())],
        },
    )
    .await
    .unwrap();

    let notice = obs.recv().await.unwrap();
    assert!(matches!(notice, Notice::Lagged { .. }));
    app.notice(notice).unwrap();
    let (_, status) = s.observe_with_status().await.unwrap();
    let rev = status.rev;
    assert!(live_rev < rev);
    let mut snapshot = replay::Snapshot::new(&mut app, status);
    loop {
        let page = replay::read(&s, snapshot, app.session.transcript.rev())
            .await
            .unwrap();
        let Some(next) = replay::apply(&mut app, page, &()) else {
            break;
        };
        snapshot = next;
    }
    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    let frame: String = out
        .shadow()
        .unwrap()
        .cells()
        .iter()
        .map(|cell| cell.ch)
        .collect();
    assert!(frame.contains("stalled stream"));

    for (rev, turn) in [(live_rev, turn), (rev, TurnId(turn.0 - 1))] {
        app.notice(Notice::Live {
            rev,
            turn: Some(turn),
            tail: LiveTail {
                text: "stale".into(),
                ..LiveTail::default()
            }
            .into(),
        })
        .unwrap();
    }
    assert_eq!(app.session.transcript.rev(), rev);
    assert_eq!(app.session.observed.rev, rev);
    assert_eq!(app.session.transcript.live().text, "stalled stream");
    assert_eq!(app.session.transcript.queued_steers().len(), 1);
    assert_eq!(app.queued(), 0);
    assert!(frame.contains("Accepted: steer while stalled"));
    assert!(!frame.contains("Alt+↑"));
    assert_eq!(app.session.transcript.items().len(), 133);
    assert_eq!(app.ui.composer.text(), "draft");
    assert_eq!(app.session.active, Some(turn));
    s.interrupt().await.unwrap();
    s.close().await.unwrap();
}

#[tokio::test]
async fn slash_resume_recovers_a_passive_reopened_turn() {
    use ion_session::{Event, Journal, SessionId, SqliteJournal, TurnMachine, WallMs};

    let rt = Runtime::builder(
        ScriptedProvider::new([Response {
            parts: vec![ContentPart::Text("recovered".into())],
            stop: StopReason::EndTurn,
            response_id: None,
            usage: None,
        }]),
        ModelRef {
            model: ModelId("model".into()),
            provider: ProviderId("test".into()),
        },
    )
    .build()
    .unwrap();
    let dir = std::env::temp_dir().join(format!("ion-tui-resume-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("journal.db");
    let mut db = SqliteJournal::open_new(&path, SessionId("resume".into())).unwrap();
    let step = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("saved".into())],
            },
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    db.commit(step.into_plan().unwrap()).unwrap();
    let turn = db.head().unwrap().active.unwrap().turn;
    drop(db);

    let session = rt.open_existing(&path).await.unwrap();
    let mut app = TuiApp::new(80, 24);
    app.sync_status(&session.status_detail().await.unwrap());
    assert!(app.session.passive);
    assert_eq!(app.session.active, Some(turn));
    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    let screen: String = frame.cells().iter().map(|cell| cell.ch).collect();
    assert!(screen.contains("Interrupted turn paused; type /recover to recover"));
    app.ui.composer.insert("/recover");
    app.key(crate::Key::Enter);
    let act = app.next_action().unwrap();
    assert_eq!(act, Action::Resume);
    let (act, res) = execute(&session, &(), act, Default::default()).await;
    let run = completed(&mut app, act, res).unwrap().unwrap();
    assert_eq!(run.turn(), turn);
    assert!(!app.session.passive);
    assert_eq!(
        run.wait().await.unwrap().outcome,
        ion_session::TurnOutcome::Completed
    );
    session.close().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn passive_interrupt_keeps_the_turn_visible() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.session.stop = Stop::Requested;
    completed(
        &mut app,
        Action::Interrupt,
        Err(RuntimeError::PassiveTurn(turn)),
    )
    .unwrap();
    assert_eq!(app.session.active, Some(turn));
    assert!(!app.stopping());
    assert!(app.session.passive);
}

#[test]
fn a_large_rejected_prompt_is_recallable_without_displacing_the_draft() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("draft");
    let turn = TurnId(1);
    let text = "x".repeat(600 * 1024);
    completed(
        &mut app,
        Action::Submit {
            intent: Intent::Start,
            text: text.clone(),
        },
        Err(RuntimeError::PassiveTurn(turn)),
    )
    .unwrap();
    assert_eq!(app.ui.composer.text(), "draft");
    assert!(
        app.ui
            .status
            .as_deref()
            .unwrap()
            .starts_with("Prompt saved in history (↑ to recall)")
    );
    app.key(crate::Key::Up);
    app.key(crate::Key::Up);
    assert_eq!(app.ui.composer.text(), text);
    app.key(crate::Key::Ctrl('e'));
    app.key(crate::Key::Down);
    assert_eq!(app.ui.composer.text(), "draft");
}

#[tokio::test]
async fn escape_before_first_poll_withdraws_prompts_and_shell_commands() {
    struct Host;
    impl TuiHost for Host {
        fn shell_call(&self, _: &str, _: bool) -> Option<ion_session::OperatorCall> {
            panic!("cancelled command reached shell preparation");
        }
    }
    for text in ["fresh prompt", "!touch unwanted"] {
        let session = Runtime::builder(
            ScriptedProvider::new([]),
            ModelRef {
                provider: ProviderId("test".into()),
                model: ModelId("test".into()),
            },
        )
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
        let before = session.status().await.unwrap();
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert(text);
        app.key(crate::Key::Enter);
        let cancel = CancellationToken::new();
        let command = execute(&session, &Host, app.next_action().unwrap(), cancel.clone());
        app.key(crate::Key::Escape);
        assert_eq!(app.session.actions.front(), Some(&Action::Interrupt));
        cancel.cancel();
        let (action, result) = command.await;
        assert_eq!(session.status().await.unwrap(), before);
        assert!(matches!(result, Err(RuntimeError::AdmissionCancelled)));
        completed(&mut app, action, result).unwrap();
        assert_eq!(app.ui.composer.text(), text);
        assert_eq!(app.shell_draft().is_some(), text.starts_with('!'));
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn escape_before_first_poll_withdraws_the_dispatched_follow_up() {
    let session = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let before = session.status().await.unwrap();
    let mut app = TuiApp::new(80, 24);
    app.activate(TurnId(1));
    app.queue_prompt("later".into(), true);
    app.settle(TurnId(1));
    let command = execute(
        &session,
        &(),
        app.next_action().unwrap(),
        Default::default(),
    );
    app.key(crate::Key::Escape);
    assert_eq!(app.session.actions.front(), Some(&Action::Interrupt));
    session.cancel_follow_ups();
    let (action, result) = command.await;
    assert_eq!(session.status().await.unwrap(), before);
    assert!(matches!(result, Err(RuntimeError::AdmissionCancelled)));
    completed(&mut app, action, result).unwrap();
    assert_eq!(app.ui.composer.text(), "later");
    session.close().await.unwrap();
}

#[tokio::test]
async fn compaction_conflict_keeps_dependent_input_with_the_retried_start() {
    let session = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let mut status = session.status_detail().await.unwrap();
    status.compacting = true;
    let mut app = TuiApp::new(80, 24);
    app.queue_prompt("generate".into(), false);
    let start = app.next_action().unwrap();
    app.queue_prompt("use staging".into(), false);
    app.queue_prompt("publish".into(), true);
    app.ui.composer.insert("draft");
    app.sync_status(&status);
    completed(&mut app, start, Err(RuntimeError::Compacting)).unwrap();
    assert_eq!(app.ui.composer.text(), "draft");
    assert_eq!(app.next_action(), None);
    status.compacting = false;
    app.sync_status(&status);
    for (id, text) in ["generate", "use staging", "publish"]
        .into_iter()
        .enumerate()
    {
        let turn = TurnId(id as u64 + 1);
        assert_eq!(
            app.next_action(),
            Some(Action::Submit {
                intent: Intent::FollowUp,
                text: text.into()
            })
        );
        app.admitted(turn);
        app.settle(turn);
    }
    assert_eq!(app.next_action(), None);
    session.close().await.unwrap();
}

#[test]
fn uncertain_admission_does_not_offer_input_for_resubmission() {
    for text in ["possibly committed", "!touch file", "!!touch file"] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert(text);
        app.key(crate::Key::Enter);
        let action = app.next_action().unwrap();
        let uncertain = ion_session::JournalError::CommitUncertain("lost receipt".into());
        assert!(completed(&mut app, action, Err(uncertain.into())).is_err());
        app.key(crate::Key::Up);
        assert!(app.ui.composer.text().is_empty());
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn busy_stdin_preserves_the_line_but_a_lost_receipt_does_not() {
    use crate::{PickerRow, app::commands::Choice};
    let mut app = TuiApp::new(80, 24);
    let id = uuid::Uuid::nil();
    app.open_menu(
        MenuScreen::ControlInput,
        vec![PickerRow {
            id: Choice::SendLine(id),
            label: "reader".into(),
            available: true,
        }],
        None,
    );
    app.key(crate::Key::Char('x'));
    let action = || Action::Interact {
        id,
        input: Some("x\n".into()),
    };
    let busy = ion_session::JournalError::Busy("busy".into());
    completed(&mut app, action(), Err(busy.into())).unwrap();
    assert_eq!(app.session.menu.as_ref().unwrap().query, "x");
    let lost = ion_session::JournalError::CommitUncertain("lost".into());
    assert!(completed(&mut app, action(), Err(lost.into())).is_err());
    assert!(app.session.menu.is_none() && app.ui.composer.text().is_empty());
}

#[test]
fn discarded_paste_cannot_resubmit_a_restored_shell_command() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("!!generate report");
    app.key(crate::Key::Enter);
    let action = app.next_action().unwrap();
    assert!(!app.holds_draft());
    app.step(crate::TermEvent::PasteAborted, None).unwrap();
    let busy = ion_session::JournalError::Busy("writer busy".into());
    completed(&mut app, action, Err(busy.into())).unwrap();
    assert_eq!(app.shell_draft(), Some(("generate report", false)));
    app.key(crate::Key::Enter);
    assert_eq!(app.next_action(), None);
    app.step(crate::TermEvent::Paste(" revised".into()), None)
        .unwrap();
    app.key(crate::Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(Action::Shell("!!generate report revised".into()))
    );
}

#[test]
fn busy_shell_restores_the_command_without_releasing_dependent_work() {
    for draft in ["", "new draft"] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert("!!generate report");
        app.key(crate::Key::Enter);
        let action = app.next_action().unwrap();
        if !draft.is_empty() {
            app.queue_prompt("publish".into(), true);
            app.ui.composer.insert(draft);
        }
        let busy = ion_session::JournalError::Busy("writer busy".into());
        completed(&mut app, action, Err(busy.into())).unwrap();
        assert!(!app.busy() && !app.session.operator);
        assert_eq!(app.next_action(), None);
        if !draft.is_empty() {
            assert_eq!(app.ui.composer.take(), "publish\n\nnew draft");
            app.key(crate::Key::Up);
        }
        assert_eq!(app.shell_draft(), Some(("generate report", false)));
    }
}

#[test]
fn image_receipt_preserves_review_and_buffered_edits_only_on_refusal() {
    use crate::{TermEvent, app::attachment::Attachment};
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("describe");
    app.session.attachment = Some(Attachment::Ready {
        path: "photo.png".into(),
        image: ion_ai::ImageData {
            media_type: "image/png".into(),
            data_b64: "AA==".into(),
        },
        model: ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
        review: Default::default(),
    });
    app.session.actions.push_back(Action::SendImage);
    app.session.task_pending = true;
    assert_eq!(app.next_action(), None);
    assert!(app.busy());
    app.session.task_pending = false;
    app.session.actions.push_back(Action::SendImage);
    let action = app.next_action().unwrap();
    let mut events = VecDeque::from([TermEvent::Resize(90, 24), TermEvent::Paste(" it".into())]);
    let out = ShadowDiff::new(Vec::new());
    app.pump_input(&mut events, &out).unwrap();
    assert_eq!(app.ui.size, (90, 24));
    assert_eq!(app.ui.composer.text(), "describe");
    let busy = ion_session::JournalError::Busy("writer busy".into());
    completed(&mut app, action, Err(busy.into())).unwrap();
    assert!(app.ui.status.as_deref().unwrap().contains("Image not sent"));
    assert!(
        matches!(&app.session.attachment, Some(Attachment::Ready { image, .. }) if image.data_b64 == "AA==")
    );
    assert_eq!(app.next_action(), None);
    app.pump_input(&mut events, &out).unwrap();
    assert_eq!(app.ui.composer.text(), "describe it");
    app.session.actions.push_back(Action::SendImage);
    let action = app.next_action().unwrap();
    let uncertain = ion_session::JournalError::CommitUncertain("lost receipt".into());
    assert!(completed(&mut app, action, Err(uncertain.into())).is_err());
    assert_eq!(app.next_action(), None);
}

#[test]
fn busy_journal_returns_a_dispatched_follow_up_without_retrying() {
    let mut app = TuiApp::new(80, 24);
    app.activate(TurnId(7));
    app.queue_prompt("next".into(), true);
    app.settle(TurnId(7));
    let action = app.next_action().unwrap();
    assert!(matches!(
        action,
        Action::Submit {
            intent: Intent::FollowUp,
            ..
        }
    ));
    let busy = ion_session::JournalError::Busy("writer busy".into());
    completed(&mut app, action, Err(RuntimeError::Journal(busy))).unwrap();
    assert_eq!(app.ui.composer.text(), "next");
    assert_eq!(app.next_action(), None);
}

#[test]
fn refused_start_returns_the_entire_dependency_chain_to_the_user() {
    for err in [
        RuntimeError::PassiveTurn(TurnId(7)),
        RuntimeError::Machine(MachineError::TurnActive(TurnId(7))),
    ] {
        let mut app = TuiApp::new(80, 24);
        app.queue_prompt("generate".into(), false);
        let start = app.next_action().unwrap();
        app.queue_prompt("publish".into(), true);
        app.queue_prompt("use staging".into(), false);
        app.ui.composer.insert("draft");
        completed(&mut app, start, Err(err)).unwrap();
        assert_eq!(app.queued(), 0);
        assert_eq!(app.ui.composer.text(), "use staging\n\npublish\n\ndraft");
        app.settle(TurnId(7));
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn refused_admission_does_not_send_dependent_followups() {
    for first in ["!generate report", "generate report"] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert(first);
        app.key(crate::Key::Enter);
        let action = app.next_action().unwrap();
        app.ui.composer.insert("publish report");
        app.key(crate::Key::AltEnter);
        app.ui.composer.insert("draft");
        let err = if matches!(action, Action::Shell(_)) {
            RuntimeError::InvalidConfig("Shell unavailable".into())
        } else {
            ion_ai::WireError::Auth("No model available".into()).into()
        };
        completed(&mut app, action, Err(err)).unwrap();
        assert_eq!(app.next_action(), None);
        assert_eq!(app.ui.composer.take(), "publish report\n\ndraft");
        app.key(crate::Key::Up);
        assert_eq!(app.ui.composer.text(), first);
    }
}

#[tokio::test]
async fn refused_input_survives_only_its_own_journal_round_trip() {
    let rt = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let old = rt.open_new(dir.path().join("old.db")).await.unwrap();
    let next = rt.open_new(dir.path().join("other.db")).await.unwrap();
    let mut app = TuiApp::new(80, 24);
    app.ui
        .composer
        .replay_input("old workspace recall".into(), true);
    app.queue_prompt("!literal prompt".into(), false);
    let action = app.next_action().unwrap();
    app.ui.composer.insert("new draft");
    completed(&mut app, action, Err(RuntimeError::AdmissionCancelled)).unwrap();
    assert_eq!(app.ui.composer.text(), "new draft");
    app.switch_draft(
        crate::app::DraftOwner::capture(&old).await.unwrap(),
        &next,
        false,
    )
    .await;
    app.reset_session();
    assert_eq!(app.ui.composer.text(), "");
    assert_eq!(app.ui.composer.history().count(), 0);
    app.resize(42, 16);
    let width = app.composer().wrap_width();
    app.switch_draft(
        crate::app::DraftOwner::capture(&next).await.unwrap(),
        &old,
        false,
    )
    .await;
    app.reset_session();
    assert_eq!(app.composer().wrap_width(), width);
    assert_eq!(app.ui.composer.text(), "new draft");
    assert_eq!(app.ui.composer.history().count(), 1);
    app.ui.composer.replay_input("older prompt".into(), true);
    app.key(crate::Key::Home);
    app.key(crate::Key::Up);
    assert_eq!(app.ui.composer.text(), "!literal prompt");
    assert!(app.ui.composer.literal());
    app.key(crate::Key::Down);
    assert_eq!(app.ui.composer.text(), "new draft");
    assert_eq!(app.next_action(), None);
    old.close().await.unwrap();
    next.close().await.unwrap();
}

#[test]
fn refused_skill_keeps_its_editable_invocation_without_overwriting_new_input() {
    let command = "/skill:report weekly";
    for draft in ["", "new draft"] {
        for err in [
            RuntimeError::AdmissionCancelled,
            RuntimeError::PassiveTurn(TurnId(7)),
            ion_ai::WireError::Auth("No model available".into()).into(),
        ] {
            let mut app = TuiApp::new(80, 24);
            app.queue_input("expanded".into(), app.delivery(false), Some(command.into()));
            let action = app.next_action().unwrap();
            app.ui.composer.insert(draft);
            completed(&mut app, action, Err(err)).unwrap();
            assert_eq!(app.next_action(), None);
            if !draft.is_empty() {
                assert_eq!(app.ui.composer.text(), draft);
                app.key(crate::Key::Home);
                app.key(crate::Key::Up);
            }
            assert_eq!(app.ui.composer.text(), command);
            assert!(!app.ui.composer.literal());
            assert!(app.session.pending.invocation.is_none());
        }
    }
}

#[test]
fn rejected_literal_skill_is_restored_without_reinterpreting_it() {
    let mut app = TuiApp::new(80, 24);
    let text = "  /skill:review exact task";
    app.ui.composer.insert("  //skill:review exact task");
    app.key(crate::Key::Enter);
    let action = app.next_action().unwrap();
    completed(
        &mut app,
        action,
        Err(ion_ai::WireError::Auth("No model available".into()).into()),
    )
    .unwrap();
    assert_eq!(app.ui.composer.text(), text);
    app.key(crate::Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: text.into(),
        })
    );
}

#[test]
fn stopped_or_failed_manual_compaction_never_releases_dependent_prompts() {
    use ion_agent::CompactOutcome;
    for (stop, outcome, status) in [
        (true, Ok(CompactOutcome::Compacted), "Context compacted"),
        (true, Ok(CompactOutcome::Cancelled), "Compaction cancelled"),
        (
            false,
            Err(RuntimeError::Wire(ion_ai::WireError::Auth("denied".into()))),
            "Compaction failed",
        ),
    ] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert("/compact");
        app.submit_command(false);
        assert_eq!(app.next_action(), Some(Action::Compact(None)));
        app.queue_prompt("continue".into(), false);
        app.ui.composer.insert("draft");
        if stop {
            app.key(crate::Key::Ctrl('c'));
            assert_eq!(app.ui.composer.text(), "continue\n\ndraft");
            assert!(
                app.activity_row(80)
                    .unwrap()
                    .text()
                    .contains("Stopping compaction")
            );
        }
        let failed = outcome.is_err();
        finish_compaction(&mut app, outcome);
        assert_eq!(app.next_action(), None);
        assert_eq!(app.ui.composer.text(), "continue\n\ndraft");
        let notice = if failed {
            &app.session.warning
        } else {
            &app.ui.status
        };
        assert!(notice.as_deref().unwrap().starts_with(status));
        assert!(!app.busy());

        // A stop request belongs only to the compaction it targeted.
        app.session.manual_compact = ManualCompact::InFlight;
        app.queue_prompt("later".into(), false);
        finish_compaction(&mut app, Ok(CompactOutcome::Compacted));
        assert_eq!(
            app.next_action(),
            Some(Action::Submit {
                intent: Intent::FollowUp,
                text: "later".into(),
            })
        );
    }
}

#[test]
fn compaction_settlement_keeps_the_recall_hint_beside_the_actual_outcome() {
    use ion_agent::CompactOutcome;
    for (outcome, status) in [
        (CompactOutcome::Cancelled, "Compaction cancelled"),
        (CompactOutcome::Compacted, "Context compacted"),
    ] {
        let mut app = TuiApp::new(80, 24);
        app.session.manual_compact = ManualCompact::InFlight;
        app.queue_prompt("review".into(), false);
        app.ui.composer.insert("!!echo local");
        app.key(crate::Key::Escape);
        finish_compaction(&mut app, Ok(outcome));
        assert_eq!(
            app.ui.status.unwrap(),
            format!("{status} — queued input saved in history (↑ to recall)")
        );
        assert_eq!(app.ui.composer.text(), "!!echo local");
    }
}

#[test]
fn late_stop_ack_preserves_newer_disclosure_feedback() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.key(crate::Key::Escape);
    let action = app.next_action().unwrap();
    assert_eq!(action, Action::Interrupt);
    app.settle(turn);
    app.key(crate::Key::Ctrl('o'));
    completed(&mut app, action, Ok(None)).unwrap();
    assert!(app.session.expanded);
    assert_eq!(app.ui.status.as_deref(), Some("Tool output expanded"));
}

#[test]
fn stopping_restores_all_followups_with_the_original_draft() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    for text in ["first", "second"] {
        app.ui.composer.insert(text);
        app.key(crate::Key::AltEnter);
    }
    app.ui.composer.insert("draft");
    app.key(crate::Key::Escape);
    let act = app.next_action().unwrap();
    assert_eq!(act, Action::Interrupt);
    app.settle(turn);
    completed(&mut app, act, Ok(None)).unwrap();
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "first\n\nsecond\n\ndraft");
    assert_eq!(app.ui.status.as_deref(), Some("2 queued prompts restored"));
}

#[tokio::test]
async fn claim_wins_before_the_ui_polls_receipts_or_sees_the_stopped_turn() {
    use ion_agent::{EventStream, StreamEvent};
    use tokio::sync::oneshot;
    let (entered, ready) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let first: EventStream = Box::pin(futures_util::stream::once(async {
        entered.send(()).unwrap();
        wait.await.unwrap();
        Ok(StreamEvent::Done(Response {
            parts: vec![ContentPart::Text("answer".into())],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        }))
    }));
    let (sent, next) = oneshot::channel();
    let second: EventStream = Box::pin(futures_util::stream::once(async {
        sent.send(()).unwrap();
        std::future::pending().await
    }));
    let session = Runtime::builder(
        ScriptedProvider::from_streams([Ok(first), Ok(second)]),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let run = session
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Text("start".into())],
        })
        .await
        .unwrap();
    ready.await.unwrap();
    let mut app = TuiApp::new(80, 24);
    app.admitted(run.turn());
    app.queue_prompt("claimed".into(), false);
    app.queue_prompt("later".into(), true);
    app.sync_steering(&session).unwrap();
    assert_eq!(app.queued(), 2);
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), next)
        .await
        .unwrap()
        .unwrap();
    // Neither the journal observer nor the ticket receiver has run.
    assert_eq!(app.queued(), 1);
    assert_eq!(app.queue().next().unwrap().preview(80).1, "later");
    app.ui.composer.insert("draft");
    app.key(crate::Key::AltUp);
    assert_eq!(app.ui.composer.text(), "later\n\ndraft");
    app.queue_prompt("not claimed".into(), false);
    app.key(crate::Key::Ctrl('c'));
    assert_eq!(app.ui.composer.text(), "not claimed\n\nlater\n\ndraft");
    assert_eq!(app.queued(), 0);
    assert_eq!(app.next_action(), Some(Action::Interrupt));
    app.sync_steering(&session).unwrap();
    assert_eq!(app.ui.composer.history().next().unwrap().text(), "claimed");
    session.interrupt().await.unwrap();
    app.settle(run.turn());
    commands::joined(&mut app, run.wait().await).unwrap();
    assert_eq!(app.ui.composer.text(), "not claimed\n\nlater\n\ndraft");
    assert_eq!(app.next_action(), None);
    session.close().await.unwrap();
}

#[tokio::test]
async fn settlement_before_claim_preserves_the_correction_ahead_of_follow_ups() {
    let session = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let turn = TurnId(1);
    for recall in [false, true] {
        let mut app = TuiApp::new(80, 24);
        app.activate(turn);
        app.queue_prompt("later".into(), true);
        app.queue_prompt("correction".into(), false);
        app.sync_steering(&session).unwrap();
        assert_eq!(app.next_action(), None);
        app.settle(turn);
        app.session.task_pending = true;
        assert_eq!(app.next_action(), None);
        app.session.task_pending = false;
        if recall {
            app.dequeue();
            assert_eq!(app.ui.composer.text(), "correction\n\nlater");
            assert_eq!(app.next_action(), None);
        } else {
            assert_eq!(
                app.next_action(),
                Some(Action::Submit {
                    intent: Intent::FollowUp,
                    text: "correction".into(),
                })
            );
            assert_eq!(app.queued(), 1);
        }
    }
    session.close().await.unwrap();
}

#[test]
fn slow_skill_expansion_obeys_the_outcome_of_the_turn_it_was_queued_on() {
    use futures_util::FutureExt;
    use ion_session::TurnOutcome;
    struct Host;
    impl TuiHost for Host {
        async fn expand_skill(&self, _: crate::SkillCommand, _: String) -> Result<String, String> {
            Ok("expanded".into())
        }
    }
    for (finish_first, outcome) in [
        (true, TurnOutcome::MaxTokens),
        (false, TurnOutcome::MaxTokens),
        (true, TurnOutcome::Completed),
        (false, TurnOutcome::Completed),
    ] {
        let mut app = TuiApp::new(80, 24);
        let turn = TurnId(1);
        app.activate(turn);
        app.skills_loaded(
            0,
            Ok(vec![crate::SkillCommand {
                name: "review".into(),
                path: "review".into(),
            }]),
        );
        let invocation = "/skill:review changes";
        app.ui.composer.insert(invocation);
        app.key(crate::Key::AltEnter);
        let mut jobs = skill::Jobs::default();
        jobs.sync(&mut app, true, &Host);
        app.settle(turn);
        let finish = |jobs: &mut skill::Jobs, app: &mut TuiApp| {
            assert!(matches!(jobs.wait().now_or_never(), Some(None)));
            jobs.sync(app, true, &Host);
        };
        if finish_first {
            finish(&mut jobs, &mut app);
        }
        let success = outcome == TurnOutcome::Completed;
        commands::joined(
            &mut app,
            Ok(ion_agent::TurnSummary {
                operator_status: None,
                agent_error: None,
                reply: None,
                turn,
                rev: ion_session::Seq(2),
                outcome,
                text: String::new(),
                answer_start: None,
                usage: Default::default(),
            }),
        )
        .unwrap();
        if !finish_first {
            finish(&mut jobs, &mut app);
        }
        if success {
            assert_eq!(
                app.next_action(),
                Some(Action::Submit {
                    intent: Intent::FollowUp,
                    text: "expanded".into(),
                })
            );
        } else {
            assert_eq!(app.ui.composer.text(), invocation);
        }
        assert_eq!(app.next_action(), None, "finish_first={finish_first}");
        assert!(!app.ui.composer.literal());
    }
}

#[test]
fn failed_automatic_summary_does_not_cancel_a_successful_turns_follow_up() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.notice(Notice::Compacting(true)).unwrap();
    app.queue_prompt("next".into(), true);
    app.notice(Notice::Compacting(false)).unwrap();
    app.notice(Notice::CompactionFailed("summary unavailable".into()))
        .unwrap();
    assert_eq!(
        app.session.warning.as_deref(),
        Some("Compaction failed: summary unavailable")
    );
    assert_eq!(app.next_action(), None);
    app.settle(turn);
    commands::joined(
        &mut app,
        Ok(ion_agent::TurnSummary {
            turn,
            rev: ion_session::Seq(2),
            outcome: ion_session::TurnOutcome::Completed,
            operator_status: None,
            agent_error: None,
            reply: None,
            text: String::new(),
            answer_start: None,
            usage: Default::default(),
        }),
    )
    .unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::FollowUp,
            text: "next".into()
        })
    );
    assert_eq!(app.next_action(), None);
}

#[test]
fn alt_enter_while_finishing_waits_for_a_successful_join() {
    use ion_session::TurnOutcome;
    for outcome in [
        TurnOutcome::MaxTokens,
        TurnOutcome::Stopped,
        TurnOutcome::Completed,
    ] {
        let mut app = TuiApp::new(80, 24);
        let turn = TurnId(1);
        let rev = ion_session::Seq(2);
        app.activate(turn);
        app.session.task_pending = true;
        app.notice(Notice::TurnSettled {
            turn,
            continuation: None,
            rev,
            outcome: outcome.clone(),
        })
        .unwrap();
        app.ui.composer.insert("publish the report");
        app.key(crate::Key::AltEnter);
        assert_eq!(app.queued(), 1);
        assert_eq!(app.next_action(), None);
        let success = outcome == TurnOutcome::Completed;
        commands::joined(
            &mut app,
            Ok(ion_agent::TurnSummary {
                turn,
                rev,
                outcome,
                operator_status: None,
                agent_error: None,
                reply: None,
                text: String::new(),
                answer_start: None,
                usage: Default::default(),
            }),
        )
        .unwrap();
        app.session.task_pending = false;
        if success {
            assert_eq!(
                app.next_action(),
                Some(Action::Submit {
                    intent: Intent::FollowUp,
                    text: "publish the report".into(),
                })
            );
        } else {
            assert_eq!(app.ui.composer.text(), "publish the report");
        }
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn unsuccessful_join_returns_dependent_input_instead_of_sending_it() {
    use ion_session::TurnOutcome;
    for outcome in [
        TurnOutcome::Failed("provider unavailable".into()),
        TurnOutcome::MaxTokens,
        TurnOutcome::Stopped,
    ] {
        let mut app = TuiApp::new(80, 24);
        let turn = TurnId(1);
        app.activate(turn);
        app.queue_prompt("follow-up".into(), true);
        app.queue_prompt("correction".into(), false);
        app.ui.composer.insert("draft");
        app.settle(turn);
        app.session.task_pending = true;
        assert_eq!(app.next_action(), None);
        app.session.task_pending = false;
        commands::joined(
            &mut app,
            Ok(ion_agent::TurnSummary {
                operator_status: None,
                agent_error: None,
                reply: None,
                turn,
                rev: ion_session::Seq(2),
                outcome,
                text: String::new(),
                answer_start: None,
                usage: Default::default(),
            }),
        )
        .unwrap();
        assert_eq!(app.ui.composer.text(), "correction\n\nfollow-up\n\ndraft");
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn retry_owns_new_input_before_the_stopped_task_joins() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.queue_prompt("retry".into(), true);
    app.key(crate::Key::Escape);
    let action = app.next_action().unwrap();
    assert_eq!(action, Action::Interrupt);
    completed(&mut app, action, Ok(None)).unwrap();
    app.session.task_pending = true;
    app.key(crate::Key::Enter);
    app.ui.composer.insert("correction");
    app.key(crate::Key::Enter);
    app.ui.composer.insert("next step");
    app.key(crate::Key::AltEnter);
    app.ui.composer.insert("draft");
    assert_eq!(app.next_action(), None);
    app.session.task_pending = false;
    app.notice(Notice::TurnSettled {
        turn,
        continuation: None,
        rev: ion_session::Seq(2),
        outcome: ion_session::TurnOutcome::Stopped,
    })
    .unwrap();
    commands::joined(
        &mut app,
        Ok(ion_agent::TurnSummary {
            turn,
            rev: ion_session::Seq(2),
            outcome: ion_session::TurnOutcome::Stopped,
            operator_status: None,
            agent_error: None,
            reply: None,
            text: String::new(),
            answer_start: None,
            usage: Default::default(),
        }),
    )
    .unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "retry".into(),
        })
    );
    assert_eq!(app.ui.composer.text(), "draft");
    let retry = TurnId(2);
    app.admitted(retry);
    assert_eq!(app.queued(), 2);
    assert_eq!(app.next_action(), None);
    app.settle(retry);
    app.dequeue();
    assert_eq!(app.ui.composer.text(), "correction\n\nnext step\n\ndraft");
}

#[test]
fn cleanup_failure_keeps_the_restored_draft_editable() {
    let mut app = TuiApp::new(80, 24);
    app.activate(TurnId(1));
    app.queue_prompt("later".into(), true);
    app.key(crate::Key::Escape);
    let action = app.next_action().unwrap();
    app.settle(TurnId(1));
    let err = RuntimeError::Tool(ion_agent::ToolError::Cleanup("hook failed".into()));
    completed(&mut app, action, Err(err.clone())).unwrap();
    commands::joined(&mut app, Err(err)).unwrap();
    assert_eq!(
        app.session
            .warning
            .as_deref()
            .unwrap()
            .matches("hook failed")
            .count(),
        1
    );
    app.key(crate::Key::Char('!'));
    assert_eq!(app.ui.composer.text(), "later!");
}

#[test]
fn automatic_compaction_accepts_steering_but_holds_followups_until_settlement() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.notice(Notice::Compacting(true)).unwrap();
    app.ui.composer.insert("next");
    app.key(crate::Key::AltEnter);
    app.ui.composer.insert("now");
    app.key(crate::Key::Enter);
    assert_eq!(app.queued(), 2);
    assert_eq!(app.next_action(), None);
    app.notice(Notice::TurnSettled {
        continuation: None,
        rev: ion_session::Seq(0),
        turn,
        outcome: ion_session::TurnOutcome::Completed,
    })
    .unwrap();
    assert_eq!(app.next_action(), None);
    app.notice(Notice::Compacting(false)).unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::FollowUp,
            text: "now".into()
        })
    );
}

#[test]
fn continuation_keeps_the_queue_and_redirects_new_steering() {
    let mut app = TuiApp::new(80, 24);
    app.activate(TurnId(1));
    app.queue_prompt("later".into(), true);
    app.notice(Notice::TurnSettled {
        turn: TurnId(1),
        continuation: Some(TurnId(2)),
        rev: ion_session::Seq(5),
        outcome: ion_session::TurnOutcome::Completed,
    })
    .unwrap();
    assert_eq!(app.next_action(), None);
    app.queue_prompt("correction".into(), false);
    assert_eq!(app.next_action(), None);
    assert_eq!(app.session.active, Some(TurnId(2)));
    assert_eq!(
        app.queue().next().unwrap().preview(80),
        ("Steer: ", "correction")
    );
}

#[test]
fn settlement_keeps_idle_shortcuts_disabled_until_the_run_joins() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    let now = Instant::now();
    let mut out = ShadowDiff::new(Vec::<u8>::new());
    app.render(now, &mut out).unwrap();
    let status = |out: &ShadowDiff<Vec<u8>>| -> String {
        out.shadow()
            .unwrap()
            .cells()
            .iter()
            .map(|cell| cell.ch)
            .collect()
    };
    assert!(status(&out).contains("Working"));
    app.notice(Notice::TurnSettled {
        continuation: None,
        rev: ion_session::Seq(0),
        turn,
        outcome: ion_session::TurnOutcome::Completed,
    })
    .unwrap();
    // The local driver still holds the run receipt. A session switch would
    // be refused, so the composer must not advertise an idle session yet.
    app.session.task_pending = true;
    for key in [crate::Key::Escape, crate::Key::Ctrl('c')] {
        app.key(key);
        app.key(key);
        assert!(app.session.armed.is_none());
        assert!(app.next_action().is_none());
        app.render(now, &mut out).unwrap();
        assert!(status(&out).contains("Finishing…"));
        assert!(!status(&out).contains("Working"));
    }
    app.session.task_pending = false;
    app.render(now, &mut out).unwrap();
    assert!(!status(&out).contains("Finishing…"));
    app.key(crate::Key::Escape);
    assert!(app.session.armed.is_some());
}

#[tokio::test]
async fn acp_command_or_bridge_edit_on_disk_blocks_stale_model_switch() {
    use crate::Key;
    struct ChangingPeerHost;
    impl crate::TuiHost for ChangingPeerHost {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            let mut catalog = crate::ModelCatalog::from(vec![crate::PickerRow {
                id: "peer/model".into(),
                label: "peer/model".into(),
                available: true,
            }]);
            catalog.agents.insert("peer".into());
            catalog
                .agent_owners
                .insert("peer".into(), "owner-at-menu-open".into());
            Ok(catalog)
        }

        fn model_owner(&self, id: &str) -> Result<Option<String>, String> {
            assert_eq!(id, "peer/model");
            Ok(Some("owner-after-disk-edit".into()))
        }

        async fn switch_model(
            &self,
            _session: &Session,
            _target: &crate::Destination,
        ) -> Result<crate::ProfileChange, String> {
            panic!("switch_model must not run after ACP owner identity changed on disk");
        }
    }

    let s = test_session().await;
    for staged in [false, true] {
        let mut app = TuiApp::new(80, 24);
        app.start_models("");
        let token = app.models_request().expect("models request");
        let mut initial = ChangingPeerHost.models().await.unwrap();
        if staged {
            initial.facts.insert(
                "peer/model".into(),
                crate::ModelFacts {
                    controls: Some(crate::ModelMeta::default()),
                    ..Default::default()
                },
            );
        }
        app.model_rows(&ChangingPeerHost, token, Ok(initial), None);
        let mut refreshed = ChangingPeerHost.models().await.unwrap();
        if staged {
            refreshed
                .agent_owners
                .insert("peer".into(), "owner-after-disk-edit".into());
        } else {
            refreshed.agents.clear();
            refreshed.agent_owners.clear();
        }
        app.model_rows(&ChangingPeerHost, token, Ok(refreshed), Some(Ok(())));
        assert_eq!(
            app.session.menu.as_ref().unwrap().selected_owner(),
            crate::ExpectedOwner::Peer(Some("owner-at-menu-open".into()))
        );
        if staged {
            app.render(Instant::now(), &mut ShadowDiff::new(Vec::new()))
                .unwrap();
            app.key(Key::Right);
            assert!(matches!(
                app.session.menu.as_ref().unwrap().screen,
                MenuScreen::Thinking
            ));
        }
        app.render(Instant::now(), &mut ShadowDiff::new(Vec::new()))
            .unwrap();
        app.key(Key::Enter);
        let action = app.next_action().expect("model switch action");
        assert!(matches!(
            host_action(&s, &ChangingPeerHost, &mut app, action).await,
            Outcome::Review
        ));
        assert_eq!(
            app.session.warning.as_deref(),
            Some("Model ownership changed on disk; reopen /model")
        );
    }
    let mut app = TuiApp::new(80, 24);
    assert!(matches!(
        host_action(
            &s,
            &ChangingPeerHost,
            &mut app,
            Action::FindModel("peer/model".into())
        )
        .await,
        Outcome::Review
    ));
    s.close().await.unwrap();
}

#[tokio::test]
async fn accepted_reload_with_a_cleanup_warning_is_not_a_rejected_target() {
    struct Host;
    impl TuiHost for Host {
        async fn reload(&self, _: &Session) -> Result<crate::ProfileChange, String> {
            Ok(crate::ProfileChange {
                meta: crate::ModelMeta {
                    context_window: Some(42_000),
                    ..Default::default()
                },
                warnings: vec!["fixture retirement failure".into()],
            })
        }
    }
    let session = test_session().await;
    let mut app = TuiApp::new(80, 24);
    let outcome = host_action(&session, &Host, &mut app, Action::Reload).await;
    assert_eq!(app.session.snapshot.meta.context_window, Some(42_000));
    assert!(
        app.session
            .warning
            .as_deref()
            .unwrap()
            .contains("fixture retirement failure")
    );
    assert!(matches!(outcome, Outcome::Handled));
    session.close().await.unwrap();
}

#[tokio::test]
async fn busy_reload_triggers_typeahead_review_barrier() {
    let s = test_session().await;
    let mut app = TuiApp::new(80, 24);
    app.activate(TurnId(1));
    app.ui.composer.insert("/reload");
    app.key(crate::Key::Enter);
    let action = app.next_action().expect("reload action");
    assert_eq!(action, Action::Reload);
    assert!(action.selects_target());
    assert!(matches!(
        host_action(&s, &(), &mut app, action).await,
        Outcome::Review
    ));
    assert_eq!(
        app.session.warning.as_deref(),
        Some("Reload when the session is idle")
    );
    s.close().await.unwrap();
}
