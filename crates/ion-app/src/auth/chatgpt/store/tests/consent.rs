use super::*;
use crate::{ChatGptPlan, auth::chatgpt::tests::with_code_response};
use ion_ai::ProviderErrorKind;

async fn sign_in_without_plan(fixture: &Fixture, renewable: bool) -> (ProfileId, Query, String) {
    let (pending, initial) = fixture.callback(None).await;
    let key = FixtureKey::new();
    let mut response: Value = serde_json::from_str(&code_reply(&initial, &key, SUBJECT)).unwrap();
    let mut scope =
        "openid profile email resource.invoke chatgpt.tokens.use.direct.extra".to_owned();
    if renewable {
        scope.push_str(" offline_access");
    } else {
        response.as_object_mut().unwrap().remove("refresh_token");
    }
    response["scope"] = json!(scope);
    let hint = response["id_token"].as_str().unwrap().to_owned();
    let profile = with_code_response(
        initial.clone(),
        &key,
        response.to_string(),
        async |provider| pending.finish_at(provider, &fixture.stop).await,
    )
    .await
    .unwrap();
    (profile, initial, hint)
}

async fn consent_callback(
    store: &ProfileStore,
    id: &ProfileId,
    stop: &CancellationToken,
) -> (PendingSignIn, Query) {
    let attempt = store.begin_plan_consent(id, stop).await.unwrap();
    deliver(attempt.url().clone(), attempt.callback(stop), None).await
}

#[tokio::test]
async fn disabled_identity_survives_reopen_and_only_same_account_can_enable_usage() {
    let fixture = Fixture::new().await;
    let stop = &fixture.stop;
    let (id, initial, hint) = sign_in_without_plan(&fixture, false).await;
    let store = fixture.reopen().await;
    let profile = store.profile(&id, stop).await.unwrap();
    assert_eq!(profile.subject(), Some(SUBJECT));
    assert_eq!(profile.email(), Some("fixture@example.invalid"));
    assert_eq!(profile.status(), ConnectionStatus::PlanDisabled);
    assert!(
        !fs::read_to_string(fixture.file(&id))
            .unwrap()
            .contains("fixture-access")
    );
    assert!(matches!(
        store.begin_sign_in(Some(&id), stop).await,
        Err(StoreError::PlanDisabled)
    ));

    let peer = Loopback::new().await;
    let base = format!("http://{}", peer.listener.local_addr().unwrap());
    let plan = ChatGptPlan::for_fixture(store.clone(), id.clone(), &base);
    assert!(matches!(
        store.access_at(&id, &peer.provider(), stop).await,
        Err(StoreError::PlanDisabled)
    ));
    let result = plan.models(stop).await;
    assert!(matches!(result, Err(failure) if failure.kind == ProviderErrorKind::Permission));
    peer.none().await;

    let (pending, consent) = consent_callback(&store, &id, stop).await;
    assert_eq!(consent["client_id"], CLIENT);
    assert_eq!(consent["ext_agent_host_id"], initial["ext_agent_host_id"]);
    assert_eq!(consent["scope"], SCOPES);
    assert_eq!(consent["prompt"], "consent");
    assert!(consent["id_token_hint"] == hint);
    assert!(!consent.contains_key("agent_name_hint"));
    assert!(!consent.contains_key("force_reconsent"));
    for name in ["state", "nonce", "code_challenge"] {
        assert_ne!(consent[name], initial[name]);
    }
    let key = FixtureKey::new();
    let result = with_token_server(consent, &key, "another-account", async |provider| {
        pending.finish_at(provider, stop).await
    })
    .await;
    assert!(matches!(result, Err(StoreError::ProfileMismatch)));
    let profile = store.profile(&id, stop).await.unwrap();
    assert_eq!(profile.subject(), Some(SUBJECT));
    assert_eq!(profile.status(), ConnectionStatus::PlanDisabled);
    assert!(
        matches!(plan.models(stop).await, Err(failure) if failure.kind == ProviderErrorKind::Permission)
    );
    peer.none().await;

    let (pending, consent) = consent_callback(&store, &id, stop).await;
    let result = with_token_server(consent, &key, SUBJECT, async |provider| {
        pending.finish_at(provider, stop).await
    })
    .await;
    assert_eq!(result.unwrap(), id);
    assert_eq!(
        store.profile(&id, stop).await.unwrap().status(),
        ConnectionStatus::Connected
    );
    assert!(matches!(
        store.begin_plan_consent(&id, stop).await,
        Err(StoreError::NotAwaitingPlanConsent)
    ));
    assert!(
        store
            .access_at(&id, &peer.provider(), stop)
            .await
            .unwrap()
            .bearer()
            == "fixture-access"
    );
    peer.none().await;
}

#[tokio::test]
async fn sign_out_fences_a_pending_consent_without_a_renewable_session() {
    let fixture = Fixture::new().await;
    let stop = &fixture.stop;
    let (id, _, hint) = sign_in_without_plan(&fixture, false).await;
    let (pending, _) = consent_callback(&fixture.store, &id, stop).await;
    let peer = Loopback::new().await;
    let provider = peer.provider();
    assert_eq!(
        fixture
            .store
            .disconnect_at(&id, &provider, stop)
            .await
            .unwrap(),
        Disconnect::NoRenewableSession
    );
    assert!(matches!(
        pending.finish_at(&provider, stop).await,
        Err(StoreError::SignInSuperseded)
    ));
    let profile = fixture.store.profile(&id, stop).await.unwrap();
    assert_eq!(profile.status(), ConnectionStatus::SignedOut);
    assert_eq!(profile.subject(), Some(SUBJECT));
    assert!(
        !fs::read_to_string(fixture.file(&id))
            .unwrap()
            .contains(&hint)
    );
    peer.none().await;
}

#[tokio::test]
async fn sign_out_revokes_the_known_disabled_grant_but_cannot_settle_a_lost_exchange() {
    for lose_response in [false, true] {
        let fixture = Fixture::new().await;
        let stop = &fixture.stop;
        let (id, _, _) = sign_in_without_plan(&fixture, true).await;
        let peer = Loopback::new().await;
        let provider = peer.provider();
        let (pending, _) = consent_callback(&fixture.store, &id, stop).await;
        let attempt_stop = CancellationToken::new();
        let (result, ()) = tokio::join!(pending.finish_at(&provider, &attempt_stop), async {
            let (mut socket, form) = peer.request("POST /token HTTP/1.1").await;
            assert_eq!(form["client_id"], CLIENT);
            if lose_response {
                attempt_stop.cancel();
            } else {
                reply(
                    &mut socket,
                    "400 Bad Request",
                    "",
                    r#"{"error":"invalid_grant"}"#,
                )
                .await;
            }
        });
        let expected = if lose_response {
            SignInError::Cancelled
        } else {
            SignInError::CodeExpired
        };
        assert_eq!(result, Err(StoreError::SignIn(expected)));
        let store = fixture.reopen().await;
        assert_eq!(
            store.profile(&id, stop).await.unwrap().status(),
            ConnectionStatus::PlanDisabled
        );
        let (result, ()) = tokio::join!(store.disconnect_at(&id, &provider, stop), async {
            let (mut socket, _) = peer.request("GET /discovery HTTP/1.1").await;
            reply(
                &mut socket,
                "200 OK",
                "",
                &json!({"issuer":ISSUER,"revocation_endpoint":peer.revoke}).to_string(),
            )
            .await;
            drop(socket);
            let (mut socket, form) = peer.request("POST /revoke HTTP/1.1").await;
            assert_eq!(form["token"], "fixture-refresh");
            assert_eq!(form["client_id"], CLIENT);
            reply(&mut socket, "200 OK", "", "").await;
        });
        let expected = if lose_response {
            Disconnect::RemoteUnconfirmed
        } else {
            Disconnect::Revoked
        };
        assert_eq!(result.unwrap(), expected);
        let saved = fs::read_to_string(fixture.file(&id)).unwrap();
        assert!(!saved.contains("credentials"));
        peer.none().await;
    }
}
