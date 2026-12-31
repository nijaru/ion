use ion_harness::{
    auth::{AuthError, AuthStatus},
    config::{ConfigError, Provider},
};

use crate::*;

pub(super) const KEY: &str = "fixture-stored-api-key";
const ENV_KEY: &str = "fixture-env-api-key";
const ENV: &str = "ION_TEST_AUTH_ROUTE_KEY";

#[tokio::test]
async fn mutations_preserve_credentials_for_other_providers() {
    let home = Home::new();
    let store = home.store();
    store.save_api_key("openai", KEY.into()).await.unwrap();
    let server = Server::new().await;
    home.login(&server, "due", 0).await;
    store.save_api_key("test_2", "other".into()).await.unwrap();
    assert_eq!(store.saved_api_keys().unwrap(), ["openai", "test_2"]);
    assert_eq!(store.api_key("openai").unwrap().as_deref(), Some(KEY));
    assert!(store.remove_api_key("test_2").await.unwrap());
    assert!(matches!(store.status(), AuthStatus::RefreshDue { .. }));
    let oauth = server.oauth();
    let (res, ()) = tokio::join!(store.ensure_fresh(None, None, &oauth), async {
        let (conn, _) = server.accept("/oauth/token").await;
        respond(
            conn,
            "400 Bad Request",
            "application/json",
            r#"{"error":"invalid_grant"}"#,
        )
        .await;
    });
    assert!(matches!(res, Err(AuthError::ReLoginRequired(_))));
    assert!(store.has_codex_record().unwrap());
    assert!(store.logout().await.unwrap());
    assert!(!store.has_codex_record().unwrap());
    assert_eq!(store.api_key("openai").unwrap().as_deref(), Some(KEY));
    assert!(store.remove_api_key("openai").await.unwrap());
    assert!(!home.path().exists());
    assert!(!store.remove_api_key("openai").await.unwrap());
}

#[tokio::test]
async fn rejects_invalid_keys_and_ids_on_read_and_write_without_disclosing_keys() {
    let home = Home::new();
    let store = home.store();
    for (id, key) in [
        ("openai-codex", KEY.into()),
        ("bad/id", KEY.into()),
        ("", KEY.into()),
        ("openai", String::new()),
        ("openai", "   ".into()),
        ("openai", format!("{KEY}\t")),
        ("openai", format!("{KEY}\x7f")),
    ] {
        let err = store.save_api_key(id, key.clone()).await.unwrap_err();
        assert!(!home.path().exists());
        assert!(!format!("{err} {err:?}").contains(KEY));
        store.save_api_key("test", KEY.into()).await.unwrap();
        fs::write(
            home.path(),
            json!({"version": 1, "api_keys": {(id): key}}).to_string(),
        )
        .unwrap();
        let err = store.saved_api_keys().unwrap_err();
        assert!(matches!(err, AuthError::UnsafeStorage(_)));
        assert!(!format!("{err} {err:?}").contains(KEY));
        fs::remove_file(home.path()).unwrap();
    }
    assert!(matches!(
        store.remove_api_key("openai-codex").await,
        Err(AuthError::SubscriptionOnly)
    ));
}

#[tokio::test]
async fn saved_keys_resolve_offline_without_exposing_secrets() {
    let probe = "ION_TEST_AUTH_ENV_PROBE";
    if std::env::var_os(probe).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "auth::keys::saved_keys_resolve_offline_without_exposing_secrets",
            ])
            .env(probe, "1")
            .env(ENV, ENV_KEY)
            .env_remove("OPENAI_API_KEY")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        return;
    }
    let home = Home::new();
    let cfg = IonHome::new(home.path().parent().unwrap().into());
    let store = home.store();
    let openai = Provider::find("openai").unwrap();
    store.save_api_key("openai", KEY.into()).await.unwrap();
    let mut route = openai.route("test");
    assert_eq!(
        cfg.resolve_endpoint(&route).unwrap().api_key.as_deref(),
        Some(KEY)
    );
    assert!(cfg.provider_credential(openai).unwrap().unwrap().saved);
    let available = cfg.catalog_availability();
    store.remove_api_key("openai").await.unwrap();
    assert!(available(&route));
    assert!(!cfg.catalog_availability()(&route));
    assert!(cfg.resolve_endpoint(&route).is_err());
    store.save_api_key("openai", KEY.into()).await.unwrap();
    route.api_key_env = Some(ENV.into());
    let c = cfg.route_credential(&route).unwrap().unwrap();
    assert!(c.saved && c.present && c.ready());
    use ion_harness::config::Credentials;
    for policy in [Credentials::Current, Credentials::EnvironmentOnly] {
        let (ep, source) = cfg.bind_endpoint(&route, policy).unwrap();
        assert_eq!(source, Some(ENV));
        assert_eq!(ep.api_key.as_deref(), Some(ENV_KEY));
    }
    let mut snapshot = cfg.catalog_credentials().unwrap();
    assert_eq!(snapshot.get("openai", Some(ENV)), Some(c.clone()));
    route.provider = "custom".into();
    route.api_key_env = None;
    route.endpoint = "http://127.0.0.1:1/v1".into();
    store.save_api_key("custom", KEY.into()).await.unwrap();
    assert!(snapshot.get("custom", None).is_none());
    assert!(
        cfg.catalog_credentials()
            .unwrap()
            .get("custom", None)
            .unwrap()
            .saved
    );
    cfg.update_config::<_, ConfigError>(|cfg| {
        cfg.select_route(route.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(
        cfg.resolve_endpoint(&route).unwrap().api_key.as_deref(),
        Some(KEY)
    );
    // Even if another session just saved a key, logout cannot adopt it.
    assert!(
        cfg.bind_endpoint(&route, Credentials::EnvironmentOnly)
            .is_err()
    );
    let saved = cfg.route_credential(&route).unwrap().unwrap();
    assert!(saved.saved);
    for text in [
        format!("{c:?} {saved:?}"),
        serde_json::to_string(&saved).unwrap(),
    ] {
        assert!(!text.contains(KEY) && !text.contains(ENV_KEY));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o644)).unwrap();
        let available = cfg.catalog_availability();
        assert!(!available(&route));
        let mut overridden = route.clone();
        overridden.api_key_env = Some(ENV.into());
        assert!(available(&overridden));
        assert!(matches!(
            cfg.route_credential(&route),
            Err(ConfigError::Auth(AuthError::UnsafeStorage(_)))
        ));
        assert!(matches!(
            cfg.resolve_endpoint(&route),
            Err(ConfigError::Auth(AuthError::UnsafeStorage(_)))
        ));
    }
}
