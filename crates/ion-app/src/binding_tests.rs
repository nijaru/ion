use super::*;
use crate::{ControlUpdate, Host, OperationOutcome, SavedSelection, Selection, Wire};
use std::fs;
use tokio_util::sync::CancellationToken;

fn route(model: &str) -> SavedSelection {
    SavedSelection {
        provider: "desktop".into(),
        model: model.into(),
        endpoint: Some("http://127.0.0.1:43129/v1/chat/completions".into()),
        wire: Some(Wire::ChatCompletions),
        api_key_env: None,
        context_window_tokens: None,
        max_output_tokens: None,
        image_input: false,
    }
}
fn control(host: Arc<Host>, session: Arc<Session>, selected: Selection) -> SessionControl {
    let resources = host.resources(session.cwd().unwrap()).unwrap();
    crate::CodingApplication::new(host, None)
        .setup(session, selected, None, None, resources)
        .unwrap()
        .into_control()
}

#[tokio::test]
async fn explicit_service_environment_skips_user_settings_and_serves_named_commands() {
    let root = std::env::temp_dir().join(format!("ion-service-env-{}", uuid::Uuid::now_v7()));
    let cwd = root.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let host = Arc::new(Host::new(root.join("config"), root.join("state")));
    let selected = host.models().save_default(&route("one")).unwrap();
    fs::write(
        host.config_root().join("settings.json"),
        b"invalid personal settings",
    )
    .unwrap();
    fs::write(host.config_root().join("commands.json"), r#"{"commands":{"check":{"description":"bound command","program":"probe","args":[],"share_with_model":false}}}"#).unwrap();
    let environment = Arc::new(
        crate::CommandEnvironment::new(
            "/bin/bash".into(),
            [("BOUND".into(), "service".into())].into(),
        )
        .unwrap()
        .with_setup("# PRIVATE_SETUP_CODE\nprobe() { printf '%s:%s' \"$BOUND\" \"$1\"; }".into())
        .unwrap(),
    );
    let session = Arc::new(
        Session::create(
            host.sessions(Some(cwd.clone())).new_path().unwrap(),
            Some(&cwd),
        )
        .unwrap(),
    );
    let resources = host.resources(&cwd).unwrap();
    let mut control = crate::CodingApplication::new(host, None)
        .with_command_environment(environment)
        .setup(session.clone(), selected, None, None, resources)
        .unwrap()
        .into_control::<()>();
    control.reload_resources().await.unwrap();
    control
        .command("check", &["$(touch forbidden)".into()], ())
        .unwrap();
    match control.next().await {
        ControlUpdate::Settled(settlement) => match settlement.outcome {
            OperationOutcome::Shell(Ok(output)) => {
                assert!(!output.is_error, "{}", output.value);
                assert_eq!(output.value["stdout"], "service:$(touch forbidden)");
            }
            _ => panic!("observed shell required"),
        },
        _ => panic!("shell settlement required"),
    }
    let history = serde_json::to_string(&session.view().unwrap().entries).unwrap();
    assert!(!history.contains("PRIVATE_SETUP_CODE"));
    assert!(!cwd.join("forbidden").exists());
    control.shutdown().await;
    drop(control);
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn navigation_preflights_and_commits_before_publishing_resources_or_preferences() {
    let root =
        std::env::temp_dir().join(format!("ion-navigation-binding-{}", uuid::Uuid::now_v7()));
    let cwd = root.join("work");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("AGENTS.md"), "ORIGINAL_NAVIGATION_RULE").unwrap();
    let host = Arc::new(Host::new(root.join("config"), root.join("state")));
    let selected = host.models().save_default(&route("one")).unwrap();
    let path = host.sessions(Some(cwd.clone())).new_path().unwrap();
    let session = Arc::new(Session::create(&path, Some(&cwd)).unwrap());
    let mut binding = control(host, session.clone(), selected);
    binding
        .select_reasoning(ion_ai::Reasoning::High)
        .await
        .unwrap();
    let before = session.context_position().unwrap();
    let moved = root.join("moved-work");
    fs::rename(&cwd, &moved).unwrap();
    assert!(binding.navigate_context(before, 0).await.is_err());
    assert_eq!(session.context_position().unwrap(), before);
    fs::rename(&moved, &cwd).unwrap();
    fs::write(cwd.join("AGENTS.md"), "CHANGED_NAVIGATION_RULE").unwrap();
    let fault = rusqlite::Connection::open(&path).unwrap();
    fault.execute_batch("CREATE TRIGGER reject_navigation BEFORE INSERT ON entries BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
    assert!(binding.navigate_context(before, 0).await.is_err());
    assert_eq!(session.context_position().unwrap(), before);
    assert_eq!(session.reasoning().unwrap(), ion_ai::Reasoning::High);
    assert!(binding.instructions().contains("ORIGINAL_NAVIGATION_RULE"));
    assert!(!binding.instructions().contains("CHANGED_NAVIGATION_RULE"));
    fault
        .execute_batch("DROP TRIGGER reject_navigation")
        .unwrap();
    drop(fault);
    let selected = binding.navigate_context(before, 0).await.unwrap();
    assert_eq!(selected.session, session.id());
    assert_eq!(selected.head_entry, 0);
    assert_eq!(
        session.reasoning().unwrap(),
        ion_ai::Reasoning::ProviderDefault
    );
    assert!(binding.instructions().contains("CHANGED_NAVIGATION_RULE"));
    binding.shutdown().await;
    drop(binding);
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn direct_shell_preflights_before_recovery_or_admission() {
    let root = std::env::temp_dir().join(format!("ion-control-{}", uuid::Uuid::now_v7()));
    let cwd = root.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let host = Arc::new(Host::new(root.join("config"), root.join("state")));
    let selected = host.models().save_default(&route("one")).unwrap();
    let path = host.sessions(Some(cwd.clone())).new_path().unwrap();
    let session = Arc::new(Session::create(&path, Some(&cwd)).unwrap());
    let interrupted = session
        .run_user_shell(
            "old command".into(),
            false,
            CancellationToken::new(),
            |_, _, _| async { panic!("fixture interruption before native execution") },
        )
        .await;
    assert!(matches!(
        interrupted,
        Err(ion_core::SessionError::Operation(
            ion_core::OperationError::TaskFailed(_)
        ))
    ));
    drop(session);
    let session = Arc::new(Session::open(&path).unwrap());
    let mut control = control(host, session.clone(), selected);
    let before = session.view().unwrap();
    fs::rename(&cwd, root.join("moved-work")).unwrap();
    control
        .shell("touch must-not-dispatch".into(), false, ())
        .unwrap();
    assert!(
        matches!(control.next().await, ControlUpdate::Settled(settlement)
        if matches!(settlement.outcome, OperationOutcome::NotDispatched(_)))
    );
    assert_eq!(session.view().unwrap().entries, before.entries);
    assert!(!root.join("moved-work/must-not-dispatch").exists());
    fs::rename(root.join("moved-work"), &cwd).unwrap();
    control.shell("printf captured".into(), false, ()).unwrap();
    assert!(control.new_session().await.is_err());
    match control.next().await {
        ControlUpdate::Settled(settlement) => assert!(
            matches!(settlement.outcome, OperationOutcome::Shell(Ok(output)) if !output.is_error)
        ),
        _ => panic!("shell settlement required"),
    }
    control.new_session().await.unwrap();
    let original = session.view().unwrap();
    assert!(
        matches!(original.entries.last(), Some(ion_core::SessionEntry::UserShellSettled { outcome: ion_core::UserShellOutcome::Observed { output, .. }, .. }) if output.value["stdout"] == "captured")
    );
    assert!(
        !control
            .session()
            .view()
            .unwrap()
            .entries
            .iter()
            .any(|entry| matches!(entry, ion_core::SessionEntry::UserShellAdmitted { .. }))
    );
    drop(control);
    drop(session);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn clone_preserves_resolved_route_without_a_store_entry() {
    let root = std::env::temp_dir().join(format!("ion-clone-route-{}", uuid::Uuid::now_v7()));
    let cwd = root.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let host = Arc::new(Host::new(root.join("config"), root.join("state")));
    let selected = host.models().save_default(&route("resolved-only")).unwrap();
    fs::remove_file(root.join("config/models.json")).unwrap();
    let session = Arc::new(
        Session::create(
            host.sessions(Some(cwd.clone())).new_path().unwrap(),
            Some(&cwd),
        )
        .unwrap(),
    );
    session.select_model(selected.identity()).unwrap();
    let identity = selected.identity();
    let mut control = control(host, session, selected);
    control
        .clone_session()
        .await
        .expect("a conversation copy retains the resolved route");
    assert_eq!(control.agent().model(), &identity);
    assert_eq!(
        control.session().model_preference().unwrap(),
        Some(identity)
    );
    drop(control);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn idle_override_and_effort_restore_as_one_selection() {
    let root = std::env::temp_dir().join(format!("ion-control-{}", uuid::Uuid::now_v7()));
    let cwd = root.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let host = Arc::new(Host::new(root.join("config"), root.join("state")));
    let mut limited = route("limited");
    limited.wire = Some(Wire::LlamaCppNoThinking);
    let limited = host.models().save_default(&limited).unwrap();
    let selected = host.models().save_default(&route("override")).unwrap();
    let path = host.sessions(Some(cwd.clone())).new_path().unwrap();
    let session = Arc::new(Session::create(&path, Some(&cwd)).unwrap());
    session.select_model(limited.identity()).unwrap();
    let mut binding = control(host.clone(), session.clone(), selected);
    binding
        .select_reasoning(ion_ai::Reasoning::High)
        .await
        .unwrap();
    let retirements = binding.retirements();
    binding.shutdown().await;
    drop(binding);
    drop(session);
    retirements.join().await.unwrap();
    let session = Arc::new(Session::open(path).unwrap());
    let selected = host
        .models()
        .choose(None, session.view().unwrap().last_model, host.credentials())
        .unwrap();
    let binding = control(host.clone(), session, selected);
    assert_eq!(binding.agent().model().model, "override");
    assert_eq!(
        binding.session().reasoning().unwrap(),
        ion_ai::Reasoning::High
    );
    drop(binding);
    drop(host);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn replacement_restores_model_and_keeps_old_binding_on_preflight_failure() {
    let root = std::env::temp_dir().join(format!("ion-control-{}", uuid::Uuid::now_v7()));
    let cwd = root.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let host = Arc::new(Host::new(root.join("config"), root.join("state")));
    let first_model = host.models().save_default(&route("one")).unwrap();
    let first_path = host.sessions(Some(cwd.clone())).new_path().unwrap();
    let first = Arc::new(Session::create(&first_path, Some(&cwd)).unwrap());
    first.select_model(first_model.identity()).unwrap();
    let mut binding = control(host.clone(), first, first_model);
    binding
        .select_reasoning(ion_ai::Reasoning::High)
        .await
        .unwrap();
    let entries = binding.session().view().unwrap().entries;
    assert!(
        binding
            .select_reasoning(ion_ai::Reasoning::BudgetTokens(128))
            .await
            .is_err()
    );
    assert_eq!(binding.session().view().unwrap().entries, entries);
    let mut limited = route("limited");
    limited.wire = Some(Wire::LlamaCppNoThinking);
    limited.api_key_env = Some("ION_TEST_ABSENT_SWITCH_ACCESS_KEY".into());
    let limited = host.models().save_default(&limited).unwrap();
    let error = binding.select_model(limited.identity()).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ion_core::AgentError>(),
        Some(ion_core::AgentError::Provider(error)) if error.kind == ion_ai::ProviderErrorKind::Authentication
    ));
    assert_eq!(binding.agent().model().model, "one");
    assert_eq!(binding.session().view().unwrap().entries, entries);
    host.models().save_default(&route("two")).unwrap();
    binding.new_session().await.unwrap();
    let second_id = binding.session_id();
    assert_eq!(binding.agent().model().model, "two");
    assert_eq!(
        binding.session().reasoning().unwrap(),
        ion_ai::Reasoning::ProviderDefault
    );
    let moved = root.join("moved-work");
    fs::rename(&cwd, &moved).unwrap();
    assert!(binding.switch_session(first_path.clone()).await.is_err());
    assert_eq!(binding.session_id(), second_id);
    assert_eq!(binding.agent().model().model, "two");
    fs::rename(&moved, &cwd).unwrap();
    binding.switch_session(first_path).await.unwrap();
    assert_eq!(binding.agent().model().model, "one");
    assert_eq!(
        binding.session().reasoning().unwrap(),
        ion_ai::Reasoning::High
    );
    assert_ne!(binding.session_id(), second_id);
    let prompts = host.config_root().join("prompts");
    fs::create_dir_all(&prompts).unwrap();
    fs::write(prompts.join("hello.md"), "Hello $1").unwrap();
    binding.reload_resources().await.unwrap();
    assert!(
        binding
            .resources()
            .templates()
            .any(|item| item.name == "hello")
    );
    drop(binding);
    drop(host);
    fs::remove_dir_all(root).unwrap();
}
