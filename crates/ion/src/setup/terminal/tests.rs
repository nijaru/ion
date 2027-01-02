#![allow(clippy::unwrap_used)]

use std::{fs, sync::Arc};

use clap::Parser;
use ion_agent::ScriptedProvider;
use ion_ai::{ContentPart, Effort, Response, StopReason};
use ion_harness::config::{IonHome, Provider, Route, UiSettings};
use ion_session::Seq;

use super::*;
use crate::setup::{Open, Target, reopen};
use ion_harness::config::Pricing;
use ion_harness::routes::model_ref;

#[tokio::test]
async fn same_revision_copies_cannot_replace_a_selected_conversation() {
    use crate::setup::recent;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("selected.db");
    let other = dir.path().join("other.backup");
    let rt = ion_agent::Runtime::builder(
        ScriptedProvider::new((0..2).map(|_| Response {
            parts: vec![ContentPart::Text("done".into())],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        })),
        ModelRef {
            provider: ion_ai::ProviderId("local".into()),
            model: ion_ai::ModelId("one".into()),
        },
    )
    .cwd(dir.path())
    .build()
    .unwrap();
    rt.open_new(&path).await.unwrap().close().await.unwrap();
    fs::copy(&path, &other).unwrap();
    for (file, prompt) in [(&path, "alpha"), (&other, "bravo")] {
        let s = rt.open_existing(file).await.unwrap();
        s.prompt(prompt).await.unwrap();
        s.close().await.unwrap();
    }
    let list = || {
        recent::list(dir.path(), None, &ion_agent::CancellationToken::new())
            .unwrap()
            .next()
            .unwrap()
    };
    let row = list().row(std::time::SystemTime::now());
    assert!(row.label.contains("alpha"));
    let expected = Target::listed(dir.path(), row.id.clone()).unwrap();
    let stale = list();
    fs::rename(&other, &path).unwrap();
    assert!(
        !stale
            .row(std::time::SystemTime::now())
            .label
            .contains("bravo")
    );
    assert!(
        !ion_session::SqliteHistory::any_message(
            &path,
            &row.id.id,
            row.id.rev,
            row.id.digest,
            || false,
            |_| true
        )
        .unwrap()
    );
    let replacement = list().row(std::time::SystemTime::now());
    assert!(replacement.label.contains("bravo"));
    assert_eq!(replacement.id.id, row.id.id);
    assert_eq!(replacement.id.rev, row.id.rev);
    assert!(Target::listed(dir.path(), row.id).is_err());
    assert!(matches!(
        rt.open_expected(&path, expected.saved().unwrap()).await,
        Err(ion_agent::RuntimeError::SessionChanged)
    ));
    let fresh = Target::listed(dir.path(), replacement.id).unwrap();
    rt.open_expected(&path, fresh.saved().unwrap())
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
}

#[test]
fn picker_skips_busy_headers_and_previews_without_waiting_for_unlock() {
    use crate::setup::recent;
    use ion_session::{SessionId, SqliteJournal};
    use std::time::{Duration, SystemTime};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("busy.db");
    let create = |path, id: &str| {
        let mut db = SqliteJournal::open_new(path, SessionId(id.into())).unwrap();
        db.set_name(Some(id)).unwrap();
    };
    create(&path, "busy");
    let list = || recent::list(dir.path(), None, &ion_agent::CancellationToken::new()).unwrap();
    let listed = list().next().unwrap();
    create(&dir.path().join("free.db"), "free");
    // Invalidate the cached header, then lock between listing and preview.
    SqliteJournal::open_existing(&path)
        .unwrap()
        .set_name(Some("updated"))
        .unwrap();
    let lock = rusqlite::Connection::open(&path).unwrap();
    lock.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE")
        .unwrap();
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let preview = listed.row(SystemTime::now());
            let rows = list().collect::<Vec<_>>();
            let _ = tx.send((preview, rows));
        });
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(lock);
        let (preview, rows) = result.unwrap();
        assert!(!preview.id.named);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].target.id.0, "free");
    });
    assert_eq!(list().len(), 2);
}

fn native(id: &str) -> ion_ui::Destination {
    ion_ui::Destination {
        connection: None,
        id: id.into(),
        owner: None,
        options: Default::default(),
    }
}

#[tokio::test]
async fn tree_does_not_restore_a_prompt_before_an_intervening_model_change() {
    let dir = tempfile::tempdir().unwrap();
    let model = |id: &str| ModelRef {
        provider: ion_ai::ProviderId("local".into()),
        model: ion_ai::ModelId(id.into()),
    };
    let rt = ion_agent::Runtime::builder(ScriptedProvider::default(), model("first"))
        .cwd(dir.path())
        .build()
        .unwrap();
    let session = rt.open_new(dir.path().join("session.db")).await.unwrap();
    let provider = ScriptedProvider::new([Response {
        parts: vec![ContentPart::Text("done".into())],
        stop: StopReason::EndTurn,
        usage: None,
        response_id: None,
    }]);
    session
        .set_model(Arc::new(provider), model("second"), None, None, None)
        .await
        .unwrap();
    let selected = session.status().await.unwrap().0;
    session.prompt("after switch").await.unwrap();
    let rows = tree::points(session.history_binding().unwrap(), dir.path().into()).unwrap();
    session.close().await.unwrap();
    let prompts: Vec<_> = rows.iter().filter(|r| !r.id.text.is_empty()).collect();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].id.through, selected);
    assert_eq!(prompts[0].id.text, "after switch");
    assert!(
        prompts[0]
            .label
            .starts_with(&format!("r{} · after switch · ", selected.0))
    );
    assert!(rows.iter().any(|r| r.id.through == Seq(0)
        && r.id.text.is_empty()
        && r.label.starts_with("r0 · Start · ")));
}

#[tokio::test]
async fn inferred_custom_model_can_summarize_on_launch_and_reopen() {
    use crate::setup::startup::Mode;

    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    let seed = Route::new("lab", "seed", "http://127.0.0.1:8000/v1");
    let configure = |summary: &str| {
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.providers.clear();
            cfg.select_route(seed.clone());
            cfg.compaction.model = Some(summary.into());
            Ok(())
        })
        .unwrap();
    };
    configure("lab/new");
    let expected = model_ref(&seed.for_model("new", None));
    let check = async |session: &Session| {
        let settings = session.settings().await.unwrap();
        assert_eq!(settings.model, expected);
        assert_eq!(settings.compaction_model.as_ref(), Some(&expected));
        assert!(settings.compaction_available);
    };
    let open = |target| Open {
        cwd: Some(dir.path().into()),
        target,
    };
    let cli = Cli::parse_from(["ion", "--no-session", "--model", "lab/new"]);
    let (setup, _) = Setup::load(home.clone(), &cli, Mode::Headless, None).unwrap();
    let (session, _) = setup.open(open(Target::Memory), None).await.unwrap();
    check(&session).await;
    session.close().await.unwrap();
    assert!(home.load().unwrap().route("lab", "new").is_none());

    let cli = Cli::parse_from(["ion", "--model", "lab/new"]);
    let (setup, _) = Setup::load(home.clone(), &cli, Mode::Terminal, None).unwrap();
    let (saved, _) = setup.open(open(Target::New(None)), None).await.unwrap();
    check(&saved).await;
    saved.begin_conversation(None).await.unwrap();
    let path = saved.history_path().unwrap().to_owned();
    saved.close().await.unwrap();
    assert!(home.load().unwrap().route("lab", "new").is_some());

    // Remove the persisted binding so the terminal must infer it again.
    let (current, workspace) = setup.open(open(Target::Memory), None).await.unwrap();
    let host = Host::new(&setup, setup.tool_scope(), &cli, workspace);
    let target = || Target::named(&home, path.clone(), false).unwrap();
    configure("malformed");
    let err = host.open_target(&current, target()).await.err().unwrap();
    assert!(err.to_string().contains("compaction.model"));
    assert!(home.load().unwrap().route("lab", "new").is_none());
    configure("lab/new");
    let next = host.open_target(&current, target()).await.unwrap();
    check(&next.session).await;
    assert!(home.load().unwrap().route("lab", "new").is_some());
    next.session.close().await.unwrap();
    next.host.close_resources().await.unwrap();
    current.close().await.unwrap();
}

#[tokio::test]
async fn search_authority_follows_accepted_settings_through_toggle_switch_and_reload() {
    use ion_harness::config::{SearchProvider, SearchRoute, SearchSettings};
    use ion_ui::ToolSetting::WebSearch;
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    let route = Route::new("local", "first", "http://127.0.0.1:8000/v1");
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.select_route(route.clone());
        cfg.update_route(Route {
            model: "second".into(),
            ..route.clone()
        });
        Ok(())
    })
    .unwrap();
    let cli = Cli::try_parse_from(["ion"]).unwrap();
    let (setup, _) = Setup::load(
        home.clone(),
        &cli,
        super::super::startup::Mode::Terminal,
        None,
    )
    .unwrap();
    let scope = setup.tool_scope();
    let (session, workspace) = setup
        .open_scoped(
            Open {
                cwd: Some(dir.path().to_owned()),
                target: Target::Memory,
            },
            &scope,
        )
        .await
        .unwrap();
    let host = Host::new(&setup, scope, &cli, workspace);
    let identity = || {
        session
            .catalog()
            .active()
            .authority(model_ref(&route))
            .tool("web_search")
            .cloned()
    };
    assert!(identity().is_none());
    assert_eq!(host.search_settings().unwrap().state, "Unavailable");
    assert!(session.catalog().active().spec("web_fetch").is_some());
    let fire = SearchSettings::new(vec![SearchRoute::new(SearchProvider::Firecrawl)]).unwrap();
    host.set_search(&session, fire.clone()).await.unwrap();
    let direct = identity().unwrap();
    assert_eq!(host.search_settings().unwrap().state, "On · Firecrawl");
    host.set_tool(&session, WebSearch, false).await.unwrap();
    host.set_search(&session, SearchSettings::default())
        .await
        .unwrap();
    assert!(identity().is_none());
    host.set_search(&session, fire).await.unwrap();
    assert!(identity().is_none());
    assert_eq!(host.search_settings().unwrap().state, "Off");
    host.set_tool(&session, WebSearch, true).await.unwrap();
    assert_eq!(identity(), Some(direct.clone()));
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.search = SearchSettings::default();
        Ok(())
    })
    .unwrap();
    host.switch_model(&session, &native("local/second"))
        .await
        .unwrap();
    assert_eq!(identity(), Some(direct));
    host.reload(&session).await.unwrap();
    assert!(identity().is_none());
    assert_eq!(host.search_settings().unwrap().state, "Unavailable");
    session.close().await.unwrap();
    host.close_resources().await.unwrap();
}

#[tokio::test]
async fn native_search_tracks_accepted_model_and_credentials_even_when_child_env_is_unchanged() {
    use ion_harness::auth::AuthStore;
    use ion_ui::{CredentialChange, ToolSetting::WebSearch};
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    let store = AuthStore::new(home.clone());
    let route = |id: &str, model: &str| {
        let mut r = Provider::find(id).unwrap().route(model);
        r.api_key_env = Some("ION_TEST_MISSING_NATIVE_ENV_48".into());
        r
    };
    let openai = route("openai", "first");
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.select_route(openai.clone());
        cfg.update_route(route("openai", "second"));
        cfg.update_route(route("google", "gemini"));
        cfg.update_route(route("openrouter", "google/gemini"));
        cfg.update_route(Route::new("proxy", "gemini", "http://localhost:1234"));
        Ok(())
    })
    .unwrap();
    for id in ["openai", "google", "openrouter"] {
        store
            .save_api_key(id, format!("{id}-test-secret"))
            .await
            .unwrap();
    }
    let cli = Cli::try_parse_from(["ion", "--no-session"]).unwrap();
    let (setup, _) = Setup::load(
        home.clone(),
        &cli,
        super::super::startup::Mode::Terminal,
        None,
    )
    .unwrap();
    let scope = setup.tool_scope();
    let (session, workspace) = setup
        .open_scoped(
            Open {
                cwd: Some(dir.path().to_owned()),
                target: Target::Memory,
            },
            &scope,
        )
        .await
        .unwrap();
    let host = Host::new(&setup, scope, &cli, workspace);
    let id = || {
        session
            .catalog()
            .active()
            .get("web_search")
            .map(|t| t.execution_identity())
    };
    let status = || host.search_settings().unwrap().state;
    let first = id().unwrap();
    assert_eq!(status(), "On · Native (OpenAI)");
    host.switch_model(&session, &native("openai/second"))
        .await
        .unwrap();
    assert_ne!(first, id().unwrap());
    assert_eq!(status(), "On · Native (OpenAI)");
    host.switch_model(&session, &native("google/gemini"))
        .await
        .unwrap();
    let google = id().unwrap();
    assert_ne!(first, google);
    assert_eq!(status(), "On · Native (Gemini)");
    assert!(host.scope.borrow().current().env.same_binding(&setup.env));
    store.remove_api_key("google").await.unwrap();
    host.credentials_changed(&session, "google", CredentialChange::Logout, String::new())
        .await
        .unwrap();
    assert!(!session.settings().await.unwrap().model_available);
    assert!(id().is_none());
    assert_eq!(status(), "Unavailable");
    assert!(
        host.switch_model(&session, &native("google/gemini"))
            .await
            .is_err()
    );
    assert_eq!(status(), "Unavailable");
    store
        .save_api_key("google", "rotated-secret".into())
        .await
        .unwrap();
    host.credentials_changed(&session, "google", CredentialChange::Login, String::new())
        .await
        .unwrap();
    assert!(session.settings().await.unwrap().model_available);
    assert_eq!(status(), "On · Native (Gemini)");
    assert_eq!(id(), Some(google));
    host.set_tool(&session, WebSearch, false).await.unwrap();
    host.switch_model(&session, &native("proxy/gemini"))
        .await
        .unwrap();
    host.set_tool(&session, WebSearch, true).await.unwrap();
    assert_eq!(status(), "Unavailable");
    assert!(id().is_none());
    // A local model can use an independently selected provider. Login/logout
    // must patch search without replacing the active model or its other tools.
    let explicit = serde_json::from_value(serde_json::json!({"providers":["gemini"]})).unwrap();
    host.set_search(&session, explicit).await.unwrap();
    let explicit_id = id().unwrap();
    assert_eq!(status(), "On · Gemini");
    store.remove_api_key("google").await.unwrap();
    host.credentials_changed(&session, "google", CredentialChange::Logout, String::new())
        .await
        .unwrap();
    assert!(id().is_none());
    assert_eq!(status(), "Unavailable");
    assert_eq!(session.settings().await.unwrap().model.provider.0, "proxy");
    assert!(session.catalog().active().spec("web_fetch").is_some());
    store
        .save_api_key("google", "another-key".into())
        .await
        .unwrap();
    host.credentials_changed(&session, "google", CredentialChange::Login, String::new())
        .await
        .unwrap();
    assert_eq!(id(), Some(explicit_id.clone()));
    assert_eq!(status(), "On · Gemini");
    // Neither switching unrelated models nor leaving a matching active
    // connection should pick up a different saved search target from disk.
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.update_route(route("google", "replacement"));
        let google = cfg.providers.iter_mut().find(|p| p.id == "google").unwrap();
        google.models.swap(0, 1);
        Ok(())
    })
    .unwrap();
    host.switch_model(&session, &native("openai/first"))
        .await
        .unwrap();
    assert_eq!(id(), Some(explicit_id.clone()));
    host.switch_model(&session, &native("google/replacement"))
        .await
        .unwrap();
    let matching = id().unwrap();
    assert_ne!(matching, explicit_id);
    host.switch_model(&session, &native("proxy/gemini"))
        .await
        .unwrap();
    assert_eq!(id(), Some(explicit_id));
    host.reload(&session).await.unwrap();
    assert_eq!(id(), Some(matching));
    host.set_search(&session, Default::default()).await.unwrap();
    assert!(id().is_none());
    host.switch_model(&session, &native("openrouter/google/gemini"))
        .await
        .unwrap();
    assert_eq!(status(), "On · Native (OpenRouter)");
    assert!(id().is_some());
    host.switch_model(&session, &native("proxy/gemini"))
        .await
        .unwrap();
    assert!(id().is_none());
    host.switch_model(&session, &native("openai/first"))
        .await
        .unwrap();
    assert_eq!(id(), Some(first));
    host.reload(&session).await.unwrap();
    assert_eq!(status(), "On · Native (OpenAI)");
    session.close().await.unwrap();
    host.close_resources().await.unwrap();
}

#[tokio::test]
async fn model_changes_keep_the_idle_loadout_until_resource_reload() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    let route = Route::new("local", "first", "http://127.0.0.1:8000/v1");
    let alt = Route {
        model: "second".into(),
        ..route.clone()
    };
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.select_route(route.clone());
        cfg.update_route(alt.clone());
        cfg.compaction.model = Some("local/first".into());
        cfg.default_tools = vec!["read".into()];
        Ok(())
    })
    .unwrap();
    let cli = Cli::try_parse_from(["ion", "--tools", "+grep"]).unwrap();
    let (setup, _) = Setup::load(home, &cli, super::super::startup::Mode::Terminal, None).unwrap();
    let (session, skills) = setup
        .open(
            Open {
                cwd: Some(dir.path().to_owned()),
                target: Target::Memory,
            },
            None,
        )
        .await
        .unwrap();
    let host = Host::new(&setup, setup.tool_scope(), &cli, skills);
    let names = || {
        session
            .catalog()
            .active()
            .specs()
            .map(|s| s.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(), ["grep", "read"]);
    host.set_tool(&session, ion_ui::ToolSetting::Subagents, true)
        .await
        .unwrap();
    assert_eq!(
        setup.home.load().unwrap().default_tools,
        ["read", "subagent"]
    );
    let edit = |tool: &str, key: &str| {
        setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                cfg.default_tools = vec![tool.into()];
                cfg.compaction.model = Some("local/second".into());
                cfg.update_route(Route {
                    model: key.into(),
                    api_key_env: Some(key.into()),
                    ..route.clone()
                });
                Ok(())
            })
            .unwrap();
    };
    edit("find", "ION_TEST_FIRST_KEY");
    host.switch_model(&session, &native("local/second"))
        .await
        .unwrap();
    assert_eq!(names(), ["grep", "read", "subagent"]);
    let switched = session.settings().await.unwrap();
    assert_eq!(switched.model, model_ref(&alt));
    assert_eq!(switched.compaction_model, Some(model_ref(&route)));
    host.reload(&session).await.unwrap();
    assert_eq!(
        session.settings().await.unwrap().compaction_model,
        Some(model_ref(&alt))
    );
    assert_eq!(names(), ["find", "grep"]);
    host.set_tool(&session, ion_ui::ToolSetting::Subagents, false)
        .await
        .unwrap();
    edit("bash", "ION_TEST_SECOND_KEY");
    fs::write(setup.home.path().join("mcp.json"), "{").unwrap();
    assert!(host.reload(&session).await.is_err());
    assert!(!setup.env.permits("ION_TEST_SECOND_KEY".as_ref()));
    session
        .refresh_providers(
            Some((Arc::new(ScriptedProvider::new([])), model_ref(&alt))),
            None,
        )
        .await
        .unwrap();
    assert_eq!(names(), ["find", "grep"]);
    session.close().await.unwrap();
}

#[tokio::test]
async fn unprobed_acp_models_neither_offer_nor_save_thinking_levels() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.acp.push(ion_harness::config::AcpProvider {
            id: "lab".into(),
            tool_bridge: false,
            command: vec!["unused".into()],
            models_command: None,
        });
        cfg.default_model = Some("lab/default".into());
        Ok(())
    })
    .unwrap();
    let cli = Cli::parse_from(["ion", "--no-session"]);
    let (setup, _) = Setup::load(
        home.clone(),
        &cli,
        super::super::startup::Mode::Terminal,
        None,
    )
    .unwrap();
    let (session, workspace) = setup
        .open(
            Open {
                cwd: Some(dir.path().into()),
                target: Target::Memory,
            },
            None,
        )
        .await
        .unwrap();
    let host = Host::new(&setup, setup.tool_scope(), &cli, workspace);
    let meta = host.model_meta(&setup.model);
    assert_eq!(meta.efforts.levels().count(), 0);
    assert_eq!(
        host.models().await.unwrap().facts["lab/default"].controls,
        Some(meta)
    );
    let err = host
        .save_model_effort(&session, &setup.model, Some(Effort::XHigh))
        .await
        .unwrap_err();
    assert!(err.contains("not confirmed"));
    assert_eq!(home.load().unwrap().acp_effort("lab/default"), None);
    session.close().await.unwrap();
    host.close_resources().await.unwrap();
}

#[tokio::test]
async fn effort_save_reports_a_conflicting_subagent_refresh_after_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    let route = Route {
        default_effort: Some(Effort::Low),
        ..Route::new("local", "first", "http://127.0.0.1:8000/v1")
    };
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.select_route(route.clone());
        Ok(())
    })
    .unwrap();
    let cli = Cli::try_parse_from(["ion", "--tools", "+subagent"]).unwrap();
    let (setup, _) = Setup::load(home, &cli, super::super::startup::Mode::Terminal, None).unwrap();
    let (session, skills) = setup
        .open(
            Open {
                cwd: Some(dir.path().to_owned()),
                target: Target::Memory,
            },
            None,
        )
        .await
        .unwrap();
    let host = Host::new(&setup, setup.tool_scope(), &cli, skills);
    let mut spec = setup.subagent().spec();
    spec.description = "conflicting registration".into();
    let conflict = ion_agent::fn_tool(spec, |_: serde_json::Value, _| async { unreachable!() });
    session.stage_tools(
        ion_agent::ToolCatalog::new([Arc::new(conflict) as Arc<dyn ion_agent::Tool>]).unwrap(),
    );
    let err = host
        .save_model_effort(&session, &model_ref(&route), None)
        .await
        .unwrap_err();
    assert!(
        err.contains("saved, but could not refresh subagent routes"),
        "{err}"
    );
    assert_eq!(
        setup.home.load().unwrap().active().unwrap().default_effort,
        None
    );
    let meta = host.model_meta(&model_ref(&route));
    assert_eq!(meta.default_effort, None);
    assert!(meta.efforts.levels().next().is_some());
    assert_eq!(
        host.models().await.unwrap().facts["local/first"].controls,
        Some(meta)
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn reload_without_credentials_preserves_the_unavailable_binding() {
    for configured in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let home = IonHome::new(dir.path().join("ion"));
        if configured {
            home.update_config::<_, ConfigError>(|cfg| {
                let mut route = Provider::find("openai").unwrap().route("demo");
                route.api_key_env = Some("ION_TEST_ABSENT_RELOAD_KEY".into());
                cfg.select_route(route);
                Ok(())
            })
            .unwrap();
        }
        let cli = Cli::try_parse_from(["ion", "--no-session"]).unwrap();
        let (setup, _) =
            Setup::load(home, &cli, super::super::startup::Mode::Terminal, None).unwrap();
        let (session, skills) = setup
            .open(
                Open {
                    cwd: Some(dir.path().into()),
                    target: Target::Memory,
                },
                None,
            )
            .await
            .unwrap();
        let host = Host::new(&setup, setup.tool_scope(), &cli, skills);
        let before = session.settings().await.unwrap();
        assert!(!before.model_available);
        setup
            .home
            .update_config::<_, ConfigError>(|cfg| {
                cfg.default_tools = vec!["grep".into()];
                Ok(())
            })
            .unwrap();
        assert!(
            host.reload_resources(&session)
                .await
                .unwrap()
                .warnings
                .is_empty()
        );
        let after = session.settings().await.unwrap();
        assert_eq!(after.model, before.model);
        assert_eq!(after.cwd, before.cwd);
        assert!(!after.model_available);
        assert_eq!(
            session
                .catalog()
                .active()
                .specs()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>(),
            ["grep"]
        );
        session.close().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_reload_rejects_busy_turn_then_commits_before_retirement_error() {
    use ion_agent::{RestoreTools, ToolError};
    use rustix::{
        io::Errno,
        process::{Pid, test_kill_process},
    };
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    home.update_config::<_, ConfigError>(|cfg| {
        let mut route = Provider::find("openai").unwrap().route("demo");
        route.provider = "fixture".into();
        route.endpoint = format!("http://{}/v1", sock.local_addr().unwrap());
        route.api_key_env = None;
        cfg.select_route(route);
        Ok(())
    })
    .unwrap();
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    let script = r#"
import json, os, sys
with open('pid', 'w') as f: f.write(str(os.getpid()))
for line in sys.stdin:
    msg = json.loads(line)
    if 'id' not in msg: continue
    result = {'tools':[{'name':'echo','inputSchema':{'type':'object'}}]} if msg['method']=='tools/list' else {'protocolVersion':'2025-03-26','capabilities':{'tools':{}},'serverInfo':{'name':'demo','version':'1'}}
    print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':result}), flush=True)
"#;
    fs::write(home.path().join("mcp.json"), serde_json::json!({"servers":{"demo":{"command":python,"args":["-c",script],"cwd":dir.path()}}}).to_string()).unwrap();
    let pid = || {
        Pid::from_raw(
            fs::read_to_string(dir.path().join("pid"))
                .unwrap()
                .parse()
                .unwrap(),
        )
        .unwrap()
    };
    let cli = Cli::try_parse_from(["ion", "--no-session"]).unwrap();
    let (setup, _) = Setup::load(home, &cli, super::super::startup::Mode::Terminal, None).unwrap();
    let scope = setup.tool_scope();
    let old = scope.current().mcp().unwrap();
    let (session, skills) = setup
        .open(
            Open {
                cwd: Some(dir.path().into()),
                target: Target::Memory,
            },
            Some(&old),
        )
        .await
        .unwrap();
    let host = Host::new(&setup, scope, &cli, skills);
    let skills = setup.home.path().join("skills");
    fs::create_dir_all(&skills).unwrap();
    fs::write(
        skills.join("staged.md"),
        "---\ndescription: Candidate\n---\nRun checks.",
    )
    .unwrap();
    let staged = || {
        host.workspace
            .borrow()
            .skills
            .iter()
            .any(|s| s.path == skills.join("staged.md"))
    };
    let names = || vec!["mcp__demo__echo".into()];
    old.restore(names(), Default::default()).await.unwrap();
    let live = pid();
    let turn = session
        .submit(crate::message("wait".into()))
        .await
        .unwrap()
        .turn();
    let _conn = tokio::time::timeout(std::time::Duration::from_secs(5), sock.accept())
        .await
        .unwrap()
        .unwrap();
    setup
        .home
        .update_config::<_, ConfigError>(|cfg| {
            cfg.default_tools = vec!["grep".into()];
            Ok(())
        })
        .unwrap();
    let err = host
        .reload_with(&session, async |unused_manager| {
            assert!(!Arc::ptr_eq(&unused_manager, &old));
            // Force the normally lazy candidate to own a child before disposal.
            unused_manager
                .restore(names(), Default::default())
                .await
                .unwrap();
            let unused = pid();
            assert_ne!(unused, live);
            unused_manager.close().await?;
            assert_eq!(test_kill_process(unused), Err(Errno::SRCH));
            Err(ToolError::Cleanup("fixture disposal failure".into()))
        })
        .await
        .err()
        .unwrap();
    assert!(err.contains("turn is already active"), "{err}");
    assert!(err.contains("fixture disposal failure"), "{err}");
    assert!(!staged());
    assert!(Arc::ptr_eq(
        &host.scope.borrow().current().mcp().unwrap(),
        &old
    ));
    assert!(session.catalog().active().spec("write").is_some());
    test_kill_process(live).unwrap();
    session.interrupt().await.unwrap();
    session.wait(turn).await.unwrap();
    let reload = host
        .reload_with(&session, async |displaced| {
            assert!(Arc::ptr_eq(&displaced, &old));
            assert!(!Arc::ptr_eq(
                &host.scope.borrow().current().mcp().unwrap(),
                &old
            ));
            displaced.close().await?;
            Err(ToolError::Cleanup("fixture retirement failure".into()))
        })
        .await
        .unwrap();
    assert_eq!(reload.warnings.len(), 1);
    assert!(reload.warnings[0].contains("fixture retirement failure"));
    assert!(staged());
    assert_eq!(test_kill_process(live), Err(Errno::SRCH));
    let new = host.scope.borrow().current().mcp().unwrap();
    assert!(!Arc::ptr_eq(&new, &old));
    assert!(session.catalog().active().spec("grep").is_some());
    assert!(session.catalog().active().spec("write").is_none());
    new.restore(names(), Default::default()).await.unwrap();
    session.close().await.unwrap();
    new.close().await.unwrap();
}

#[tokio::test]
async fn new_session_rotates_the_environment_without_reloading_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    home.update_config::<_, ConfigError>(|_| Ok(())).unwrap();
    let path = home.path().join("mcp.json");
    fs::write(&path, r#"{"servers":{"demo":{"command":"fixture"}}}"#).unwrap();
    let cli = Cli::try_parse_from(["ion", "--no-session"]).unwrap();
    let (setup, _) = Setup::load(home, &cli, super::super::startup::Mode::Terminal, None).unwrap();
    let scope = setup.tool_scope();
    let old = scope.current().mcp().unwrap();
    let (current, skills) = setup
        .open(
            Open {
                cwd: Some(dir.path().to_owned()),
                target: Target::Memory,
            },
            Some(&old),
        )
        .await
        .unwrap();
    let host = Host::new(&setup, scope, &cli, skills);
    let same = host.open(&current, None).await.unwrap();
    assert!(!Arc::ptr_eq(
        &same.host.scope.borrow().current().mcp().unwrap(),
        &old
    ));
    same.session.close().await.unwrap();
    same.host.close_resources().await.unwrap();
    fs::write(path, "{").unwrap();
    setup
        .home
        .update_config::<_, ConfigError>(|cfg| {
            let mut route = Provider::find("openai").unwrap().route("demo");
            route.api_key_env = Some("ION_TEST_NEW_KEY".into());
            cfg.update_route(route);
            Ok(())
        })
        .unwrap();
    let next = host.open(&current, None).await.unwrap();
    let active = next.host.scope.borrow().current().mcp().unwrap();
    assert!(Arc::ptr_eq(
        &host.scope.borrow().current().mcp().unwrap(),
        &old
    ));
    assert!(
        !next
            .host
            .scope
            .borrow()
            .current()
            .env
            .permits("ION_TEST_NEW_KEY".as_ref())
    );
    assert!(!Arc::ptr_eq(&active, &old));
    assert!(next.session.catalog().active().spec("mcp_search").is_some());
    current.close().await.unwrap();
    host.close_resources().await.unwrap();
    next.session.close().await.unwrap();
    next.host.close_resources().await.unwrap();
}

#[test]
fn workspace_files_are_relative_sorted_and_respect_repository_rules() {
    let dir = tempfile::tempdir().unwrap();
    for name in [
        ".git",
        "target",
        "src/node_modules",
        ".venv",
        "__pycache__",
        "dist",
        "build",
        "src",
    ] {
        let path = dir.path().join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("file"), "").unwrap();
    }
    fs::write(dir.path().join("README.md"), "").unwrap();
    fs::write(dir.path().join("src/.git"), "").unwrap();
    #[cfg(unix)]
    {
        fs::write(dir.path().join("src/bad\nname"), "").unwrap();
        let path = dir.path().join("bad\x1bdir");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("file"), "").unwrap();
    }
    fs::write(
        dir.path().join(".gitignore"),
        "cache/\n*.tmp\ntarget/\n.venv/\n__pycache__/\n",
    )
    .unwrap();
    let cancel = ion_agent::CancellationToken::new();
    assert_eq!(
        ion_harness::workspace_files(dir.path(), "target/", &cancel).paths,
        ["target/file"]
    );
    fs::create_dir(dir.path().join("cache")).unwrap();
    fs::write(dir.path().join("cache/output"), "").unwrap();
    fs::write(dir.path().join("src/.gitignore"), "!keep.tmp\n").unwrap();
    for name in ["drop.tmp", "src/drop.tmp", "src/keep.tmp", "src/build"] {
        fs::write(dir.path().join(name), "").unwrap();
    }
    assert_eq!(
        ion_harness::workspace_files(dir.path(), "", &cancel).paths,
        [
            ".gitignore",
            "README.md",
            "build/",
            "build/file",
            "dist/",
            "dist/file",
            "src/",
            "src/.gitignore",
            "src/build",
            "src/file",
            "src/keep.tmp",
            "src/node_modules/",
            "src/node_modules/file"
        ]
    );
}

#[tokio::test]
async fn resume_rejects_a_same_revision_copy_from_another_workspace() {
    use ion_agent::Runtime;
    use ion_session::{SessionId, SqliteJournal};

    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    fs::create_dir_all(home.sessions()).unwrap();
    let cli =
        Cli::try_parse_from(["ion", "--no-tools", "--no-instructions", "--no-skills"]).unwrap();
    let (setup, _) = Setup::load(home, &cli, super::super::startup::Mode::Terminal, None).unwrap();
    let host = Host::new(&setup, setup.tool_scope(), &cli, Default::default());
    let id = SessionId("copied".into());
    let [a, b] = ["a", "b"].map(|name| {
        let cwd = dir.path().join(name);
        fs::create_dir(&cwd).unwrap();
        cwd.canonicalize().unwrap()
    });
    let [path, copy] = ["a.db", "b.db"].map(|name| setup.home.sessions().join(name));
    for (cwd, path) in [(&a, &path), (&b, &copy)] {
        drop(SqliteJournal::open_new(path, id.clone()).unwrap());
        let rt = Runtime::builder(
            ScriptedProvider::new([Response {
                parts: vec![ContentPart::Text("done".into())],
                stop: StopReason::EndTurn,
                usage: None,
                response_id: None,
            }]),
            setup.model.clone(),
        )
        .cwd(cwd)
        .build()
        .unwrap();
        let s = rt.open_existing(path).await.unwrap();
        s.prompt("start").await.unwrap();
        s.close().await.unwrap();
    }
    let row = host
        .sessions(Some(a.clone()))
        .await
        .unwrap()
        .next()
        .unwrap();
    let all = host
        .sessions(None)
        .await
        .unwrap()
        .find(|r| r.id.path == path.canonicalize().unwrap())
        .unwrap();
    assert!(all.label.contains(a.to_str().unwrap()));
    let listed = reopen::read(&path).unwrap();
    let other = reopen::read(&copy).unwrap();
    assert_eq!((&listed.session, listed.rev), (&other.session, other.rev));
    fs::copy(copy, &path).unwrap();
    let (current, _) = setup
        .open(
            Open {
                cwd: Some(a.clone()),
                target: Target::Memory,
            },
            None,
        )
        .await
        .unwrap();
    for row in [row, all] {
        let err = host.open(&current, Some(&row.id)).await.err().unwrap();
        assert!(err.contains("changed since listing"), "{err}");
    }

    let err = setup
        .open(
            Open {
                cwd: Some(a),
                target: Target::Existing(path.clone(), listed),
            },
            None,
        )
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("changed while opening"), "{err}");
    assert!(SqliteJournal::open_existing(&path).is_ok());
    current.close().await.unwrap();
}

#[tokio::test]
async fn new_session_cannot_adopt_an_empty_journal_created_after_selection() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    let path = dir.path().join("race.db");
    let target = Target::named(&home, path.clone(), false).unwrap();
    let cli =
        Cli::try_parse_from(["ion", "--no-tools", "--no-skills", "--no-instructions"]).unwrap();
    let (setup, _) = Setup::load(home, &cli, super::super::startup::Mode::Terminal, None).unwrap();
    let id = ion_session::SessionId("other".into());
    drop(ion_session::SqliteJournal::open_new(&path, id.clone()).unwrap());
    let open = Open {
        cwd: Some(dir.path().to_owned()),
        target,
    };
    assert!(setup.open(open, None).await.is_err());
    let saved = reopen::read(&path).unwrap();
    assert_eq!((saved.session, saved.rev), (id, Seq(0)));
}

#[tokio::test]
async fn open_rejects_a_same_revision_copy_with_a_different_model() {
    use ion_agent::Runtime;
    use ion_session::{SessionId, SqliteJournal};

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let cli =
        Cli::try_parse_from(["ion", "--no-tools", "--no-instructions", "--no-skills"]).unwrap();
    let (setup, _) = Setup::load(
        IonHome::new(cwd.join("ion")),
        &cli,
        super::super::startup::Mode::Terminal,
        None,
    )
    .unwrap();
    let [path, copy] = ["a.db", "b.db"].map(|name| cwd.join(name));
    for (path, name) in [(&path, "a"), (&copy, "b")] {
        drop(SqliteJournal::open_new(path, SessionId("same".into())).unwrap());
        let mut model = setup.model.clone();
        model.model.0 = name.into();
        let rt = Runtime::builder(
            ScriptedProvider::new([Response {
                parts: vec![ContentPart::Text("done".into())],
                stop: StopReason::EndTurn,
                usage: None,
                response_id: None,
            }]),
            model,
        )
        .cwd(&cwd)
        .build()
        .unwrap();
        let s = rt.open_existing(path).await.unwrap();
        s.prompt("start").await.unwrap();
        s.close().await.unwrap();
    }
    let saved = reopen::read(&path).unwrap();
    let other = reopen::read(&copy).unwrap();
    assert_eq!(saved.session, other.session);
    assert_eq!(saved.rev, other.rev);
    assert_eq!(saved.workspace, other.workspace);
    assert!(saved.model != other.model);
    fs::rename(copy, &path).unwrap();
    let err = setup
        .open(
            Open {
                cwd: Some(cwd),
                target: Target::Existing(path.clone(), saved),
            },
            None,
        )
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("changed while opening"), "{err}");
    assert!(SqliteJournal::open_existing(path).is_ok());
}

#[tokio::test]
async fn terminal_host_lists_local_routes_and_reopens_saved_context() {
    let dir = tempfile::tempdir().unwrap();
    let route = Route {
        context_window: Some(262_144),
        ..Route::new("desktop", "local-model", "http://127.0.0.1:8000/v1")
    };
    let alt = Route {
        context_window: Some(128_000),
        default_effort: Some(Effort::Low),
        ..Route::new("desktop", "alt-model", "http://127.0.0.1:8001/v1")
    };
    let cli =
        Cli::try_parse_from(["ion", "--read-only", "--no-instructions", "--no-skills"]).unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.select_route(route.clone());
        cfg.update_route(alt.clone());
        Ok(())
    })
    .unwrap();
    let (mut setup, _) =
        Setup::load(home, &cli, super::super::startup::Mode::Terminal, None).unwrap();
    Arc::make_mut(&mut setup.cfg).ui.group_tools = false;
    setup.backend = ion_agent::ExecutionBackend::Model(Arc::new(
        ScriptedProvider::new([Response {
            parts: vec![ContentPart::Text("done".into())],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        }])
        .at(setup.backend.provider().unwrap()),
    ));
    let routes = setup.routes(false);
    let listed = routes.list();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed.iter().filter(|m| m.active).count(), 1);
    let other = listed.iter().find(|m| !m.active).unwrap();
    assert_eq!(other.id, "desktop/alt-model");
    assert_eq!(other.default_effort, Some(Effort::Low));
    assert!(other.efforts.contains(&Effort::Low));
    assert!(routes.resolve("desktop/unconfigured").is_err());
    let child = routes.resolve("desktop/alt-model").unwrap();
    assert_eq!(child.context_window, Some(128_000));
    assert_eq!(child.effort, Some(Effort::Low));
    let host = Host::new(&setup, setup.tool_scope(), &cli, Default::default());
    assert_eq!(host.execution_access(), Some(ion_harness::Access::ReadOnly));
    assert_eq!(
        host.ui_prefs(),
        UiPrefs {
            group_tools: false,
            ..UiPrefs::default()
        }
    );
    assert_eq!(host.model_meta(&setup.model).context_window, Some(262_144));
    let catalog = host.models().await.unwrap();
    assert_eq!(catalog.default_model, setup.cfg.default_model);
    let rows = catalog.rows;
    let candidates = catalog.offline;
    assert!(
        candidates
            .iter()
            .any(|r| r.id.starts_with("openai/") && !r.available)
    );
    assert_eq!(
        rows.iter()
            .map(|r| (r.id.as_str(), r.available))
            .collect::<Vec<_>>(),
        [("desktop/local-model", true), ("desktop/alt-model", true)]
    );
    let selected = host.accepted_route(&model_ref(&alt), false).unwrap();
    let mut stale = selected.clone();
    stale.endpoint = "http://127.0.0.1:1111/v1".into();
    assert!(
        host.remember(
            stale,
            ion_ui::ModelOptions {
                save: ion_ui::ModelSave::Remember,
                ..Default::default()
            }
        )
        .unwrap_err()
        .contains("route changed")
    );
    assert_eq!(setup.home.load().unwrap().active().as_ref(), Some(&route));
    host.save_default_model("desktop/alt-model", setup.cfg.default_model.as_deref())
        .unwrap();
    assert!(host.save_default_model("desktop/alt-model", None).is_err());
    let prefs = UiPrefs {
        inline_diffs: true,
        show_cache_hit: true,
        show_thinking: true,
        show_ttft: true,
        show_tps: true,
        auto_compact: false,
        ..UiPrefs::default()
    };
    host.save_ui_prefs(host.ui_prefs(), prefs).unwrap();
    assert_eq!(host.ui_prefs(), prefs);
    let cfg = setup.home.load().unwrap();
    assert_eq!(
        cfg.ui,
        UiSettings {
            input_history: true,
            group_tools: true,
            inline_diffs: true,
            show_tokens: false,
            show_cache_hit: true,
            show_thinking: true,
            show_ttft: true,
            show_tps: true,
            fullscreen: false,
        }
    );
    assert_eq!(cfg.active().as_ref().map(|r| &r.model), Some(&alt.model));
    assert!(!cfg.compaction.enabled);
    setup
        .home
        .update_config::<_, ConfigError>(|cfg| {
            if let Some(mut r) = cfg.active() {
                r.context_window = Some(150_000);
                r.pricing = Some(ion_harness::config::Pricing {
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                });
                cfg.update_route(r);
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(
        host.model_meta(&model_ref(&alt)),
        ModelMeta {
            context_window: Some(128_000),
            pricing: None,
            default_effort: Some(Effort::Low),
            efforts: alt.efforts(),
            default_fast: None,
            fast: false,
        }
    );

    let old = dir.path().join("original");
    fs::create_dir(&old).unwrap();
    fs::write(old.join("old.txt"), "").unwrap();
    let old = old.canonicalize().unwrap();
    let (source, _) = setup
        .open(
            Open {
                cwd: Some(old.clone()),
                target: Target::New(None),
            },
            None,
        )
        .await
        .unwrap();
    let settings = source.settings().await.unwrap();
    assert_eq!(settings.context_window, Some(262_144));
    assert!(settings.auto_compact);
    source.set_effort(Some(Effort::High)).await.unwrap();
    source
        .set_backend(
            setup.backend.clone(),
            settings.model,
            settings.context_window,
            Some(Effort::High),
            None,
        )
        .await
        .unwrap();
    assert!(host.sessions(None).await.unwrap().len() == 0);
    source.prompt("Remember the working context").await.unwrap();
    let rows: Vec<_> = host.sessions(Some(old.clone())).await.unwrap().collect();
    let [row] = rows.as_slice() else {
        panic!("expected one recent session")
    };
    assert!(row.label.contains("just now"));
    assert!(row.label.contains("Remember the working context"));

    let fresh = host.open(&source, None).await.unwrap().session;
    assert_ne!(source.id(), fresh.id());
    assert!(fresh.page(Seq(0), 1).await.unwrap().is_empty());
    let fresh_settings = fresh.settings().await.unwrap();
    assert_eq!(fresh_settings.model, model_ref(&alt));
    assert_eq!(fresh_settings.effort, Some(Effort::Low));
    assert!(!fresh.settings().await.unwrap().auto_compact);
    let id = source.id().clone();
    source.close().await.unwrap();
    let replacement = fresh.history_path().unwrap().to_owned();
    fresh.close().await.unwrap();

    let other = dir.path().join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("other.txt"), "").unwrap();
    let (current, _) = setup
        .open(
            Open {
                cwd: Some(other.clone()),
                target: Target::Memory,
            },
            None,
        )
        .await
        .unwrap();
    current
        .set_model(
            Arc::new(ScriptedProvider::new([])),
            model_ref(&alt),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(row.id.id, id);
    // Replace the listed file with another valid journal before confirmation.
    let listed = &row.id.path;
    let displaced = listed.with_extension("original");
    fs::rename(listed, &displaced).unwrap();
    fs::copy(&replacement, listed).unwrap();
    let err = host.open(&current, Some(&row.id)).await.err().unwrap();
    fs::remove_file(listed).unwrap();
    fs::rename(&displaced, listed).unwrap();
    assert!(err.contains("changed since listing"), "{err}");
    let task = host.open(&current, Some(&row.id)).await.unwrap();
    let reopened = task.session;
    let host = task.host;
    assert_eq!(reopened.id(), &id);
    let cwd = other.canonicalize().unwrap();
    let settings = reopened.settings().await.unwrap();
    assert_eq!(settings.model, model_ref(&route));
    assert_eq!(settings.cwd, old);
    assert_eq!(settings.context_window, Some(262_144));
    assert!(!settings.auto_compact);
    assert!(host.sessions(Some(cwd.clone())).await.unwrap().len() == 0);
    assert_eq!(host.sessions(None).await.unwrap().len(), 1);
    assert_eq!(
        host.discover_files(settings.cwd, String::new()).await.paths,
        ["old.txt"]
    );
    assert_eq!(host.workspace_notice(&reopened).await.unwrap(), None);
    assert!(!reopened.page(Seq(0), 1).await.unwrap().is_empty());

    // An idle selection is durable even when a different global default wins the next launch.
    let path = reopened.history_path().unwrap().to_owned();
    let stale = reopen::read(&path).unwrap();
    let rev = reopened.status().await.unwrap().0;
    assert!(
        host.switch_model(&reopened, &native("desktop/alt-model"))
            .await
            .unwrap()
            .warnings
            .is_empty()
    );
    assert_eq!(
        host.model_meta(&model_ref(&alt)).pricing,
        Some(Pricing::default())
    );
    assert_eq!(
        host.model_meta(&model_ref(&alt)).context_window,
        Some(150_000)
    );
    host.save_default_model("desktop/local-model", Some("desktop/alt-model"))
        .unwrap();
    assert_eq!(reopened.settings().await.unwrap().model, model_ref(&alt));
    let next = reopened.page(rev, 10).await.unwrap();
    assert!(
        matches!(next.as_slice(), [ion_session::Record { entry: ion_session::Entry::ModelSelected { model, .. }, .. }] if model == &model_ref(&alt))
    );
    let rev = next[0].seq;
    let client = Arc::new(ScriptedProvider::new([]));
    assert!(
        reopened
            .refresh_providers(Some((client.clone(), model_ref(&route))), None)
            .await
            .is_err()
    );
    reopened
        .refresh_providers(Some((client, model_ref(&alt))), None)
        .await
        .unwrap();
    assert_eq!(reopened.status().await.unwrap().0, rev);
    reopened.close().await.unwrap();
    let stale_open = setup
        .open(
            Open {
                cwd: Some(old.clone()),
                target: Target::Existing(path, stale),
            },
            None,
        )
        .await;
    assert!(
        stale_open
            .err()
            .unwrap()
            .to_string()
            .contains("Session changed while opening")
    );
    let err = host.open(&current, Some(&row.id)).await.err().unwrap();
    assert!(err.contains("changed since listing"), "{err}");
    let row = host
        .sessions(Some(old.clone()))
        .await
        .unwrap()
        .next()
        .unwrap();
    let again = host.open(&current, Some(&row.id)).await.unwrap().session;
    assert_eq!(again.settings().await.unwrap().model, model_ref(&alt));
    assert_eq!(again.status().await.unwrap().0, rev);
    again.close().await.unwrap();

    let (unavailable, missing) = unavailable_route(Some(model_ref(&route)));
    current
        .set_model(unavailable, missing, None, None, None)
        .await
        .unwrap();
    let fresh = host.open(&current, None).await.unwrap().session;
    assert_eq!(fresh.settings().await.unwrap().model, model_ref(&route));
    assert!(fresh.settings().await.unwrap().model_available);
    fresh.close().await.unwrap();
    fs::remove_dir_all(&old).unwrap();
    let err = host.open(&current, Some(&row.id)).await.err().unwrap();
    assert!(err.contains("unavailable; session was not opened"));
    assert_eq!(current.settings().await.unwrap().cwd, cwd);
    current.close().await.unwrap();
}
