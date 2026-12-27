use std::future::poll_fn;

use ion_agent::{EventStream, ModelProvider};
use ion_ai::http::{Endpoint, WireFormat};
use ion_ai::{ModelId, ModelRef, ProviderId, Request, StreamEvent};
use ion_harness::auth::CodexProvider;

use crate::*;

fn endpoint(server: &Server) -> Endpoint {
    Endpoint {
        wire: WireFormat::CodexResponses,
        base_url: format!("{}/backend-api/codex", server.url())
            .parse()
            .unwrap(),
        api_key: None,
        headers: vec![],
        chat_token_field: None,
        chat_reasoning: None,
    }
}

fn request() -> std::sync::Arc<Request> {
    std::sync::Arc::new(Request {
        model: ModelRef {
            provider: ProviderId("openai-codex".into()),
            model: ModelId("gpt-6.2-sol".into()),
        },
        system: vec!["fixture instructions".into()],
        messages: vec![],
        tools: vec![],
        max_output: 100,
        effort: None,
        inactive_tools: Vec::new(),
        tool_history: None,
        settings_history: None,
        validated_tools: false,
        store_responses: false,
        continuation: None,
        native_summary: None,
        session_id: None,
        cache_retention: Default::default(),
    })
}

fn assert_auth(req: &HttpRequest, token: &str) {
    assert_eq!(req.headers["authorization"], format!("Bearer {token}"));
    assert_eq!(req.headers["chatgpt-account-id"], ACCOUNT);
    let doc: Value = serde_json::from_str(&req.body).unwrap();
    assert_eq!(doc["model"], "gpt-6.2-sol");
    assert_eq!(doc["max_output_tokens"], 100);
    assert!(doc.get("instructions").is_none());
    assert_eq!(
        doc["input"],
        json!([{"role":"developer","content":"fixture instructions"}])
    );
    assert_eq!(doc["store"], false);
}

async fn next(rx: &mut EventStream) -> Result<StreamEvent, ion_ai::WireError> {
    poll_fn(|cx| rx.as_mut().poll_next(cx)).await.unwrap()
}

#[tokio::test]
async fn quota_is_passive_and_bound_to_the_requesting_provider() {
    let server = Server::new().await;
    let home = Home::new();
    home.login(&server, "old", 3600).await;
    let open = || CodexProvider::new(home.store(), server.oauth(), endpoint(&server)).unwrap();
    let provider = open();
    let limits = provider.quota().unwrap();
    let other = open();
    let serve = async {
        let (conn, req) = server.accept("/backend-api/codex/responses").await;
        assert_auth(&req, &jwt(ACCOUNT, "old"));
        respond(conn, "429 Too Many Requests", "application/json\r\nx-codex-primary-window-minutes: 10080\r\nx-codex-primary-used-percent: 100\r\nx-codex-primary-reset-at: 1900000000", "{}").await;
    };
    let (out, ()) = timeout(WAIT, async {
        tokio::join!(provider.stream(request()), serve)
    })
    .await
    .unwrap();
    assert!(out.is_err());
    assert!(other.quota().unwrap().latest().is_empty());

    // A slow consumer can retain a snapshot through another request. Missing
    // headers replace the whole report, including the previous weekly window.
    let first = limits.latest();
    let serve = async {
        let (conn, _) = server.accept("/backend-api/codex/responses").await;
        respond(conn, "429 Too Many Requests", "application/json", "{}").await;
    };
    let (out, ()) = timeout(WAIT, async {
        tokio::join!(provider.stream(request()), serve)
    })
    .await
    .unwrap();
    assert!(out.is_err());
    assert!(limits.latest().is_empty());
    assert_eq!(first[0].minutes, 10080);
}

#[tokio::test]
async fn priority_is_opt_in_and_changes_execution_identity() {
    let server = Server::new().await;
    let home = Home::new();
    home.login(&server, "old", 3600).await;
    let provider = || CodexProvider::new(home.store(), server.oauth(), endpoint(&server)).unwrap();
    let normal = provider();
    let fast = provider().with_priority(true);
    assert_ne!(normal.execution_identity(), fast.execution_identity());
    for (p, expected) in [(&normal, None), (&fast, Some("priority"))] {
        let serve = async {
            let (conn, req) = server.accept("/backend-api/codex/responses").await;
            let doc: Value = serde_json::from_str(&req.body).unwrap();
            assert_eq!(doc.get("service_tier").and_then(Value::as_str), expected);
            respond(conn, "400 Bad Request", "application/json", "{}").await;
        };
        let (out, ()) = timeout(WAIT, async { tokio::join!(p.stream(request()), serve) })
            .await
            .unwrap();
        assert!(out.is_err());
    }
}

#[tokio::test]
async fn retries_pre_stream_401_once_without_changing_identity() {
    for retry_succeeds in [true, false] {
        let server = Server::new().await;
        let home = Home::new();
        home.login(&server, "old", 3600).await;
        let p = CodexProvider::new(home.store(), server.oauth(), endpoint(&server)).unwrap();
        let old = jwt(ACCOUNT, "old");
        let new = jwt(ACCOUNT, "new");
        let serve = async {
            let (conn, req) = server.accept("/backend-api/codex/responses").await;
            assert_auth(&req, &old);
            respond(
                conn,
                "401 Unauthorized",
                "application/json",
                &json!({"error":{"message":old}}).to_string(),
            )
            .await;
            let (conn, req) = server.accept("/oauth/token").await;
            assert_eq!(req.form()["refresh_token"], REFRESH);
            let joining =
                CodexProvider::new(home.store(), server.oauth(), endpoint(&server)).unwrap();
            assert_eq!(joining.execution_identity(), p.execution_identity());
            respond(
                conn,
                "200 OK",
                "application/json",
                &json!({"access_token":new,"refresh_token":"rotated"}).to_string(),
            )
            .await;
            let (conn, req) = server.accept("/backend-api/codex/responses").await;
            assert_auth(&req, &new);
            if retry_succeeds {
                respond(conn, "200 OK", "text/event-stream", "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.done\",\"response\":{\"id\":\"id\",\"status\":\"completed\"}}\n\n").await;
            } else {
                respond(
                    conn,
                    "401 Unauthorized",
                    "application/json",
                    &json!({"error":{"message":new}}).to_string(),
                )
                .await;
            }
        };
        let (out, ()) = timeout(WAIT, async { tokio::join!(p.stream(request()), serve) })
            .await
            .unwrap();
        if retry_succeeds {
            let mut rx = out.unwrap();
            assert_eq!(
                next(&mut rx).await.unwrap(),
                StreamEvent::TextDelta("ok".into())
            );
            assert!(matches!(next(&mut rx).await.unwrap(), StreamEvent::Done(_)));
        } else {
            let err = out.err().unwrap();
            assert!(err.is_unauthorized());
            assert!(!err.to_string().contains(&new));
        }
        let rebuilt = CodexProvider::new(home.store(), server.oauth(), endpoint(&server)).unwrap();
        assert_eq!(p.execution_identity(), rebuilt.execution_identity());
        assert!(!p.execution_identity().contains(&old));
        assert!(!p.execution_identity().contains(&new));
        assert_eq!(home.record()["refresh_token"], "rotated");
        assert_eq!(home.record()["generation"], 2);
    }
}

#[tokio::test]
async fn account_replaced_before_401_is_not_fenced_or_refreshed() {
    let server = Server::new().await;
    let home = Home::new();
    home.login(&server, "old", 3600).await;
    let replacement = server
        .exchange(&json!({
            "access_token":jwt("another-account","new"),"refresh_token":REFRESH,"expires_in":0
        }))
        .await;
    let store = home.store();
    let p = CodexProvider::new(store.clone(), server.oauth(), endpoint(&server)).unwrap();
    let (out, ()) = timeout(WAIT, async {
        tokio::join!(p.stream(request()), async {
            let (conn, req) = server.accept("/backend-api/codex/responses").await;
            assert_auth(&req, &jwt(ACCOUNT, "old"));
            store.save_login(replacement).await.unwrap();
            respond(conn, "401 Unauthorized", "application/json", "{}").await;
        })
    })
    .await
    .unwrap();
    assert!(out.err().unwrap().to_string().contains("account changed"));
    let row = home.record();
    assert_eq!(row["account_id"], "another-account");
    assert!(row["refresh_in_flight"].is_null());
}

#[tokio::test]
async fn forbidden_or_mid_stream_error_never_refreshes() {
    for streamed in [false, true] {
        let server = Server::new().await;
        let home = Home::new();
        home.login(&server, "old", 3600).await;
        let p = CodexProvider::new(home.store(), server.oauth(), endpoint(&server)).unwrap();
        let old = jwt(ACCOUNT, "old");
        let serve = async {
            let (conn, req) = server.accept("/backend-api/codex/responses").await;
            assert_auth(&req, &old);
            let msg = format!("expired {old} for {ACCOUNT}");
            if streamed {
                let err = json!({"type":"response.done", "response":{"status":"failed","error":{"code":"invalid_api_key","message":msg}}});
                respond(conn, "200 OK", "text/event-stream", &format!("data: {{\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}}\n\ndata: {err}\n\n")).await;
            } else {
                respond(
                    conn,
                    "403 Forbidden",
                    "application/json",
                    &json!({"error":{"message":msg}}).to_string(),
                )
                .await;
            }
        };
        let (out, ()) = timeout(WAIT, async { tokio::join!(p.stream(request()), serve) })
            .await
            .unwrap();
        let err = if streamed {
            let mut rx = out.unwrap();
            assert_eq!(
                next(&mut rx).await.unwrap(),
                StreamEvent::TextDelta("hi".into())
            );
            timeout(WAIT, next(&mut rx)).await.unwrap().unwrap_err()
        } else {
            out.err().unwrap()
        };
        assert!(!err.is_unauthorized());
        assert!(!err.to_string().contains(&old));
        assert!(!err.to_string().contains(ACCOUNT));
        assert_eq!(home.record()["generation"], 1);
    }
}

#[tokio::test]
async fn provider_pins_the_account_until_reopened() {
    let server = Server::new().await;
    let home = Home::new();
    let err = CodexProvider::new(home.store(), server.oauth(), endpoint(&server))
        .err()
        .unwrap();
    assert!(err.to_string().contains("run ion login"));
    home.login(&server, "old", 3600).await;
    let p = CodexProvider::new(home.store(), server.oauth(), endpoint(&server)).unwrap();
    home.store()
        .save_login(
            server
                .exchange(
                    &json!({"access_token":jwt("another-account","new"),"refresh_token":REFRESH,"expires_in":0}),
                )
                .await,
        )
        .await
        .unwrap();
    let err = timeout(WAIT, p.stream(request()))
        .await
        .unwrap()
        .err()
        .unwrap();
    assert!(err.to_string().contains("account changed"));
    assert!(home.record()["refresh_in_flight"].is_null());
    let rebuilt = CodexProvider::new(home.store(), server.oauth(), endpoint(&server)).unwrap();
    assert_ne!(p.execution_identity(), rebuilt.execution_identity());
}
