use ion_harness::auth::{
    AuthError, AuthStatus, Callback, DEFAULT_CALLBACK_PORT, callback_redirect_uri, parse_access_jwt,
};
use sha2::{Digest, Sha256};

use crate::*;

#[tokio::test]
async fn pasted_pkce_callback_without_listener_and_jwt_expiry_fallback() {
    let server = Server::new().await;
    let oauth = server.oauth();
    let pkce = Pkce::generate();
    let redirect = callback_redirect_uri(DEFAULT_CALLBACK_PORT);
    assert_eq!(redirect, "http://localhost:1455/auth/callback");
    let redirect = redirect.as_str();
    let url = pkce.authorize_url(&oauth, redirect);
    assert_eq!(url.path(), "/oauth/authorize");
    let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    for (k, v) in [
        ("response_type", "code"),
        ("client_id", "fixture-client"),
        ("redirect_uri", redirect),
        ("scope", "openid profile email offline_access"),
        ("code_challenge_method", "S256"),
        ("state", pkce.state()),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", "ion"),
    ] {
        assert_eq!(query[k], v);
    }
    assert_eq!(query.len(), 10);
    assert_eq!(URL_SAFE_NO_PAD.decode(pkce.state()).unwrap().len(), 32);
    assert_ne!(pkce.state(), Pkce::generate().state());
    let code = parse_callback_url(
        &format!("{redirect}?code={CODE}&state={}", pkce.state()),
        DEFAULT_CALLBACK_PORT,
        pkce.state(),
    )
    .ok()
    .unwrap();
    assert!(!format!("{code:?} {pkce:?}").contains(CODE));
    assert!(!format!("{pkce:?}").contains(pkce.state()));
    let access = jwt(ACCOUNT, "first");
    assert_eq!(
        parse_access_jwt(&access).unwrap(),
        (ACCOUNT.into(), Some(4_000_000_000))
    );
    for bad in [
        "opaque",
        "e30.e30=.signature",
        "e30.e30.signature",
        "a.b.c.d",
    ] {
        assert!(parse_access_jwt(bad).is_err());
    }
    let (tok, verifier) = tokio::join!(oauth.exchange(code, &pkce, redirect), async {
        let (conn, req) = server.accept("/oauth/token").await;
        let mut form = req.form();
        assert_eq!(form.len(), 5);
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["client_id"], "fixture-client");
        assert_eq!(form["code"], CODE);
        assert_eq!(form["redirect_uri"], redirect);
        let verifier = form.remove("code_verifier").unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(&verifier).unwrap().len(), 64);
        assert_eq!(
            query["code_challenge"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier))
        );
        respond(
            conn,
            "200 OK",
            "application/json",
            &json!({"access_token":access, "refresh_token":REFRESH}).to_string(),
        )
        .await;
        verifier
    });
    let tok = tok.unwrap();
    let home = Home::new();
    let store = home.store();
    let dbg = format!("{tok:?}");
    for secret in [&access, REFRESH, CODE, pkce.state(), &verifier] {
        assert!(!dbg.contains(secret));
    }
    store.save_login(tok).await.unwrap();
    assert_eq!(
        store.status(),
        AuthStatus::Ready {
            account_id: ACCOUNT.into(),
            expires_at: 4_000_000_000
        }
    );
    let tok = store.ensure_fresh(None, None, &oauth).await.unwrap();
    assert!(!format!("{tok:?}").contains(&access));
}

#[tokio::test]
async fn callback_ignores_other_paths_and_wrong_state_without_echo() {
    let cb = Callback::bind_port(0).await.unwrap();
    let state = "keep-this-state-private";
    let port = cb.port();
    let url = callback_redirect_uri(port);
    let server = async {
        for (path, status) in [
            ("/favicon.ico".into(), "404"),
            (
                format!("/auth/callback?code={CODE}&state=wrong-state&error=access_denied"),
                "400",
            ),
            (format!("/auth/callback?code={CODE}&state={state}"), "200"),
        ] {
            let mut conn = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();
            conn.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut buf = String::new();
            conn.read_to_string(&mut buf).await.unwrap();
            assert!(buf.starts_with(&format!("HTTP/1.1 {status}")));
            for secret in [CODE, state, "wrong-state", "access_denied"] {
                assert!(!buf.contains(secret));
            }
        }
    };
    let (code, ()) = timeout(WAIT, async { tokio::join!(cb.wait(state), server) })
        .await
        .unwrap();
    assert!(code.is_ok());
    assert!(
        parse_callback_url(
            &format!("http://127.0.0.1:{port}/auth/callback?state={state}&code={CODE}"),
            port,
            state
        )
        .is_ok()
    );
    for bad in [
        CODE.into(),
        format!("https://localhost:{port}/auth/callback?state={state}&code={CODE}"),
        format!("http://remote.test:{port}/auth/callback?state={state}&code={CODE}"),
        format!(
            "http://localhost:{}/auth/callback?state={state}&code={CODE}",
            u32::from(port) + 1
        ),
        format!("http://localhost:{port}/oops/../auth/callback?state={state}&code={CODE}"),
        format!("{url}?state=wrong&code={CODE}"),
        format!("{url}?state={state}&code="),
        format!("{url}?state={state}&state={state}&code={CODE}"),
    ] {
        assert!(matches!(
            parse_callback_url(&bad, port, state),
            Err(AuthError::Callback)
        ));
    }
    let err = parse_callback_url(
        &format!("{url}?state={state}&error=access_denied&error_description={CODE}"),
        port,
        state,
    )
    .err()
    .unwrap();
    assert!(matches!(
        err,
        AuthError::Authorization(Some("access_denied"))
    ));
    assert!(!format!("{err:?} {err}").contains(CODE));
}

#[tokio::test]
async fn device_pending_then_exchange_and_save_private_file() {
    let server = Server::new().await;
    let oauth = server.oauth();
    let home = Home::new();
    let saved = async {
        assert_eq!(oauth.device_verification_url().path(), "/codex/device");
        let code = oauth.request_device_code().await.unwrap();
        assert_eq!(code.user_code(), "ABCD-1234");
        let tok = oauth.finish_device_with_timeout(code, WAIT).await.unwrap();
        home.store().save_login(tok).await.unwrap();
    };
    let served = async {
        let (conn, req) = server.accept("/api/accounts/deviceauth/usercode").await;
        assert_eq!(
            serde_json::from_str::<Value>(&req.body).unwrap(),
            json!({"client_id":"fixture-client"})
        );
        respond(
            conn,
            "200 OK",
            "application/json",
            r#"{"device_auth_id":"device-id","usercode":"ABCD-1234","interval":"0"}"#,
        )
        .await;
        for (status, body) in [
            ("403 Forbidden", "pending"),
            ("404 Not Found", "pending"),
            (
                "200 OK",
                r#"{"authorization_code":"device-secret","code_challenge":"device-challenge","code_verifier":"device-verifier"}"#,
            ),
        ] {
            let (conn, req) = server.accept("/api/accounts/deviceauth/token").await;
            assert_eq!(
                serde_json::from_str::<Value>(&req.body).unwrap(),
                json!({"device_auth_id":"device-id", "user_code":"ABCD-1234"})
            );
            respond(conn, status, "application/json", body).await;
        }
        let (conn, req) = server.accept("/oauth/token").await;
        let form = req.form();
        assert_eq!(form["code"], "device-secret");
        assert_eq!(form["code_verifier"], "device-verifier");
        assert_eq!(
            form["redirect_uri"],
            format!("{}/deviceauth/callback", server.url())
        );
        respond(
            conn,
            "200 OK",
            "application/json",
            &json!({"access_token":jwt(ACCOUNT,"device"), "refresh_token": REFRESH}).to_string(),
        )
        .await;
    };
    timeout(WAIT, async { tokio::join!(saved, served) })
        .await
        .unwrap();
    assert!(home.store().status().is_usable());
    assert_eq!(home.record()["generation"], 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for path in [home.path(), home.path().with_file_name("auth.lock")] {
            assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o600);
        }
    }
}

#[tokio::test]
async fn oauth_diagnostics_allowlist_without_urls_or_response_bodies() {
    let server = Server::new().await;
    let oauth = server.oauth();
    for error in ["invalid_grant", "raw-secret-error"] {
        let pkce = Pkce::generate();
        let redirect = "http://localhost:1455/auth/callback";
        let code = parse_callback_url(
            &format!("{redirect}?code={CODE}&state={}", pkce.state()),
            1455,
            pkce.state(),
        )
        .ok()
        .unwrap();
        let (res, ()) = tokio::join!(oauth.exchange(code, &pkce, redirect), async {
            let (conn, req) = server.accept("/oauth/token").await;
            respond(conn, "400 Bad Request", "application/json", &json!({"error":error,"error_description":req.body,"refresh_token":REFRESH,"access_token":jwt(ACCOUNT,"secret")}).to_string()).await;
        });
        let err = res.unwrap_err();
        let msg = format!("{err:?} {err}");
        assert!(msg.contains("400"));
        assert_eq!(msg.contains("invalid_grant"), error == "invalid_grant");
        for secret in [
            "raw-secret-error",
            CODE,
            REFRESH,
            pkce.state(),
            redirect,
            "code_verifier",
            "access_token",
        ] {
            assert!(!msg.contains(secret));
        }
    }
}

#[tokio::test]
async fn token_exchange_does_not_follow_redirects() {
    let server = Server::new().await;
    let oauth = server.oauth();
    let pkce = Pkce::generate();
    let redirect = "http://localhost:1455/auth/callback";
    let code = parse_callback_url(
        &format!("{redirect}?code={CODE}&state={}", pkce.state()),
        1455,
        pkce.state(),
    )
    .unwrap();
    let (res, ()) = timeout(WAIT, async {
        tokio::join!(oauth.exchange(code, &pkce, redirect), async {
            let (mut conn, _) = server.accept("/oauth/token").await;
            let msg = format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {}/elsewhere?secret={CODE}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n", server.url());
            conn.write_all(msg.as_bytes()).await.unwrap();
        })
    }).await.unwrap();
    let err = res.unwrap_err();
    assert!(matches!(
        err,
        AuthError::Http {
            status: 307,
            code: None
        }
    ));
    assert!(!format!("{err:?} {err}").contains(CODE));
}

#[test]
fn issuer_requires_https_unless_on_loopback_and_rejects_url_extras() {
    for issuer in [
        "https://auth.example.test",
        "http://localhost:4922",
        "http://127.0.0.1",
        "http://[::1]",
    ] {
        assert!(OAuthEndpoints::new(issuer, "client").is_ok());
    }
    for issuer in [
        "http://auth.example.test",
        "http://127.0.0.2",
        "https://auth.example.test#frag",
        "http://localhost?query",
        "http://secret@localhost",
    ] {
        assert!(OAuthEndpoints::new(issuer, "client").is_err());
    }
}
