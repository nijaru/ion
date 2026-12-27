use std::{
    future::{Future, poll_fn},
    task::Poll,
};

use ion_harness::auth::{AuthError, AuthStatus};

use super::keys::KEY;
use crate::*;

#[tokio::test]
async fn due_refresh_is_fenced_coalesced_and_preserves_old_refresh_token() {
    let home = Home::new();
    let server = Server::new().await;
    home.login(&server, "old", 299).await;
    let (a, b) = (home.store(), home.store());
    a.save_api_key("openai", KEY.into()).await.unwrap();
    assert!(matches!(a.status(), AuthStatus::RefreshDue { .. }));
    let oauth = server.oauth();
    let old = jwt(ACCOUNT, "old");
    let fresh = jwt(ACCOUNT, "fresh");
    let first = a.ensure_fresh(None, None, &oauth);
    let (first, second) = timeout(WAIT, async {
        tokio::join!(first, async {
            let (conn, req) = server.accept("/oauth/token").await;
            assert_eq!(
                req.form(),
                BTreeMap::from([
                    ("grant_type".into(), "refresh_token".into()),
                    ("client_id".into(), "fixture-client".into()),
                    ("refresh_token".into(), REFRESH.into()),
                ])
            );
            assert_eq!(home.record()["refresh_in_flight"]["generation"], 2);
            assert_eq!(b.api_key("openai").unwrap().as_deref(), Some(KEY));
            assert!(matches!(b.status(), AuthStatus::RefreshDue { .. }));
            let mut second = std::pin::pin!(b.ensure_fresh(Some(&old), Some(ACCOUNT), &oauth));
            poll_fn(|cx| {
                assert!(second.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            respond(
                conn,
                "200 OK",
                "application/json",
                &json!({"access_token":fresh}).to_string(),
            )
            .await;
            second.await
        })
    })
    .await
    .unwrap();
    assert_eq!(first.unwrap().access_token, fresh);
    assert_eq!(second.unwrap().access_token, fresh);
    let row = home.record();
    assert!(row["refresh_in_flight"].is_null());
    assert_eq!(row["refresh_token"], REFRESH);
    assert_eq!(row["generation"], 2);
    assert_eq!(b.api_key("openai").unwrap().as_deref(), Some(KEY));
    assert!(matches!(b.status(), AuthStatus::Ready { .. }));
}

#[test]
fn cancelling_a_lock_waiter_releases_the_blocking_pool() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    rt.block_on(async {
        let home = Home::new();
        let store = home.store();
        store.save_api_key("openai", KEY.into()).await.unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(home.path().parent().unwrap().join("auth.lock"))
            .unwrap();
        lock.lock().unwrap();
        assert!(
            timeout(std::time::Duration::from_millis(100), store.logout())
                .await
                .is_err()
        );
        let barrier = timeout(
            std::time::Duration::from_secs(1),
            tokio::task::spawn_blocking(|| ()),
        )
        .await;
        drop(lock);
        barrier
            .expect("cancelled auth waiter still holds the only blocking thread")
            .unwrap();
    });
}

#[tokio::test]
async fn logout_serializes_with_a_refresh_and_cannot_be_undone() {
    let home = Home::new();
    let server = Server::new().await;
    home.login(&server, "old", 0).await;
    let (a, b) = (home.store(), home.store());
    let oauth = server.oauth();
    let (res, removed) = timeout(WAIT, async {
        tokio::join!(a.ensure_fresh(None, None, &oauth), async {
            let (conn, _) = server.accept("/oauth/token").await;
            let mut logout = std::pin::pin!(b.logout());
            poll_fn(|cx| {
                assert!(logout.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            respond(
                conn,
                "200 OK",
                "application/json",
                &json!({"access_token":jwt(ACCOUNT,"new")}).to_string(),
            )
            .await;
            logout.await
        })
    })
    .await
    .unwrap();
    assert!(res.is_ok());
    assert!(removed.unwrap());
    assert!(!home.path().exists());
    assert_eq!(a.status(), AuthStatus::SignedOut);
    assert!(matches!(
        a.ensure_fresh(Some("old"), None, &oauth).await,
        Err(AuthError::SignedOut)
    ));
    assert!(!b.logout().await.unwrap());
}

#[tokio::test]
async fn refresh_failure_dispositions_persist_without_replaying() {
    let home = Home::new();
    let server = Server::new().await;
    let oauth = server.oauth();
    for (status, body, fenced, reason) in [
        (
            "500 Internal Server Error",
            json!({"error":"server_error","detail":REFRESH}),
            true,
            "refresh outcome uncertain",
        ),
        (
            "400 Bad Request",
            json!({"error":"refresh_token_reused","detail":REFRESH}),
            false,
            "refresh token reused",
        ),
        (
            "401 Unauthorized",
            json!({"code":"refresh_token_expired","error":"unrecognized","message":REFRESH}),
            false,
            "refresh token expired",
        ),
        (
            "401 Unauthorized",
            json!({"error":"refresh_token_revoked"}),
            false,
            "refresh token revoked",
        ),
        (
            "401 Unauthorized",
            json!({"error":"refresh_token_invalidated"}),
            false,
            "refresh token revoked",
        ),
        (
            "400 Bad Request",
            json!({"error":"invalid_grant"}),
            false,
            "refresh grant invalid",
        ),
        (
            "400 Bad Request",
            json!({"error":REFRESH}),
            false,
            "refresh credentials rejected",
        ),
        (
            "200 OK",
            json!({"access_token":jwt("different-account","new")}),
            false,
            "ChatGPT account changed",
        ),
    ] {
        home.login(&server, "old", 0).await;
        let store = home.store();
        let (res, ()) = tokio::join!(store.ensure_fresh(None, None, &oauth), async {
            let (conn, _) = server.accept("/oauth/token").await;
            assert!(home.record()["refresh_in_flight"].is_object());
            respond(conn, status, "application/json", &body.to_string()).await;
        });
        let err = res.unwrap_err();
        assert!(matches!(err, AuthError::ReLoginRequired(_)));
        assert!(err.to_string().contains(reason));
        assert!(!format!("{err:?} {err}").contains(REFRESH));
        let row = home.record();
        assert_eq!(row["refresh_in_flight"].is_object(), fenced);
        assert_eq!(row["relogin_required"].is_null(), fenced);
        assert_eq!(row["account_id"], ACCOUNT);
        let status = home.store().status();
        assert!(matches!(status, AuthStatus::ReLoginRequired(_)));
        assert!(status.label().contains(reason));
        assert!(!status.label().contains(REFRESH));
        let err = timeout(WAIT, home.store().ensure_fresh(None, None, &oauth))
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains(reason));
    }
    let generation = home.record()["generation"].as_u64().unwrap();
    home.login(&server, "login-again", 3600).await;
    let row = home.record();
    assert!(row["refresh_in_flight"].is_null() && row["relogin_required"].is_null());
    assert_eq!(row["generation"], generation + 1);
    assert!(home.store().status().is_usable());
}

#[tokio::test]
async fn drain_waits_for_a_detached_refresh_to_save_the_rotated_token() {
    let home = Home::new();
    let server = Server::new().await;
    home.login(&server, "old", 0).await;
    let oauth = server.oauth();
    let store = home.store();
    let endpoints = oauth.clone();
    let task =
        tokio::spawn(async move { store.ensure_fresh(None, Some(ACCOUNT), &endpoints).await });
    let (conn, _) = server.accept("/oauth/token").await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(home.record()["refresh_in_flight"].is_object());
    let mut drain = std::pin::pin!(AuthStore::drain_in_flight());
    poll_fn(|cx| {
        assert!(drain.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let fresh = jwt(ACCOUNT, "fresh");
    respond(
        conn,
        "200 OK",
        "application/json",
        &json!({"access_token":fresh,"refresh_token":"rotated-fixture"}).to_string(),
    )
    .await;
    timeout(WAIT, drain).await.unwrap();
    let row = home.record();
    assert_eq!(row["access_token"], fresh);
    assert!(row["refresh_in_flight"].is_null());
    assert_eq!(row["refresh_token"], "rotated-fixture");
}

#[tokio::test]
async fn truncated_refresh_response_leaves_a_durable_fence() {
    let home = Home::new();
    let server = Server::new().await;
    home.login(&server, "old", 0).await;
    let oauth = server.oauth();
    let store = home.store();
    let (res, ()) = timeout(WAIT, async {
        tokio::join!(store.ensure_fresh(None, None, &oauth), async {
            let (mut conn, _) = server.accept("/oauth/token").await;
            assert!(home.record()["refresh_in_flight"].is_object());
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{")
                .await
                .unwrap();
            conn.shutdown().await.unwrap();
        })
    })
    .await
    .unwrap();
    assert!(matches!(
        res,
        Err(AuthError::ReLoginRequired("refresh outcome uncertain"))
    ));
    let row = home.record();
    assert!(row["refresh_in_flight"].is_object());
    assert!(row["relogin_required"].is_null());
    let err = timeout(WAIT, home.store().ensure_fresh(None, None, &oauth))
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.to_string().contains("outcome uncertain"));
    home.login(&server, "after-loss", 3600).await;
    assert!(home.store().status().is_usable());
}

#[tokio::test]
async fn truncated_unauthorized_refresh_retains_the_http_status() {
    let home = Home::new();
    let server = Server::new().await;
    home.login(&server, "old", 0).await;
    let store = home.store();
    let oauth = server.oauth();
    let (res, ()) = timeout(WAIT, async {
        tokio::join!(store.ensure_fresh(None, Some(ACCOUNT), &oauth), async {
            let (mut conn, _) = server.accept("/oauth/token").await;
            conn.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 50\r\n\r\n{")
                .await
                .unwrap();
            conn.shutdown().await.unwrap();
        })
    })
    .await
    .unwrap();
    assert!(matches!(
        res,
        Err(AuthError::ReLoginRequired("refresh credentials rejected"))
    ));
    assert!(home.record()["refresh_in_flight"].is_null());
}

#[cfg(unix)]
#[tokio::test]
async fn unsafe_storage_is_refused_without_opening_or_mutating_it() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let home = Home::new();
    let server = Server::new().await;
    let oauth = server.oauth();
    let path = home.path();
    let target = path.with_file_name("untouched");
    let doc =
        br#"{"version":1,"openai_codex":null,"api_keys":{"openai":"fixture-stored-api-key"}}"#;
    fs::write(&target, doc).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let store = home.store();
    for case in [
        "symlink",
        "hard link",
        "fifo",
        "permissions",
        "oversized",
        "corrupt",
    ] {
        match case {
            "symlink" => symlink(&target, &path).unwrap(),
            "hard link" => fs::hard_link(&target, &path).unwrap(),
            "fifo" => assert!(
                std::process::Command::new("mkfifo")
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            ),
            "permissions" => {
                fs::write(&path, doc).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            }
            _ => {
                fs::write(
                    &path,
                    if case == "corrupt" {
                        REFRESH.as_bytes().to_vec()
                    } else {
                        vec![0; 256 * 1024 + 1]
                    },
                )
                .unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        assert!(
            matches!(store.status(), AuthStatus::UnsafeStorage(_)),
            "{case}"
        );
        for err in [
            store.ensure_fresh(None, None, &oauth).await.unwrap_err(),
            store.api_key("openai").unwrap_err(),
        ] {
            assert!(matches!(err, AuthError::UnsafeStorage(_)), "{case}");
            let text = format!("{err:?} {err}");
            assert!(!text.contains(REFRESH) && !text.contains(KEY));
        }
        assert!(
            matches!(store.logout().await, Err(AuthError::UnsafeStorage(_))),
            "{case}"
        );
        assert_eq!(fs::read(&target).unwrap(), doc);
        fs::remove_file(&path).unwrap();
    }
}
