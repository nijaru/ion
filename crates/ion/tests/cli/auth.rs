use std::{collections::BTreeMap, io, net::Ipv4Addr};

use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
};
use url::{Url, form_urlencoded};

use super::*;

#[path = "auth/keys.rs"]
mod keys;

pub(super) const FIRST: &str = "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiY2xpLWFjY291bnQifSwiZXhwIjo0MDAwMDAwMDAwLCJqdGkiOiJmaXJzdCJ9.signature";
const SECOND: &str = "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiY2xpLWFjY291bnQifSwiZXhwIjo0MDAwMDAwMDAwLCJqdGkiOiJzZWNvbmQifQ.signature";
const ANTHROPIC_KEY: &str = "cli-anthropic-key-secret";
const CODE: &str = "cli-browser-code-secret";
const REFRESH: &str = "cli-refresh-secret";
const ROTATED: &str = "cli-rotated-refresh-secret";
const DEVICE_ID: &str = "cli-device-id-secret";
const DEVICE_CODE: &str = "cli-device-code-secret";
const DEVICE_VERIFIER: &str = "cli-device-verifier-secret";
const API_KEY: &str = "cli-openai-key-not-for-codex";
const CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const MODEL: &str = "gpt-6.2-sol";

fn redacted(s: &str) {
    for secret in [
        FIRST,
        SECOND,
        CODE,
        REFRESH,
        ROTATED,
        DEVICE_ID,
        DEVICE_CODE,
        DEVICE_VERIFIER,
        API_KEY,
        ANTHROPIC_KEY,
    ] {
        assert!(!s.contains(secret), "credential leaked");
    }
}

fn checked(out: Output) -> String {
    redacted(&String::from_utf8_lossy(&out.stderr));
    let text = success(out);
    redacted(&text);
    text
}

async fn listen() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

fn url(sock: &TcpListener) -> String {
    format!("http://{}", sock.local_addr().unwrap())
}

pub(super) async fn request(
    sock: &TcpListener,
    path: &str,
) -> (TcpStream, BTreeMap<String, String>, String) {
    timeout(WAIT, async {
        let (mut conn, _) = sock.accept().await.unwrap();
        let mut rx = BufReader::new(&mut conn);
        let mut line = String::new();
        rx.read_line(&mut line).await.unwrap();
        assert_eq!(line.trim(), format!("POST {path} HTTP/1.1"));
        let mut hdr = BTreeMap::new();
        loop {
            line.clear();
            assert_ne!(rx.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (key, val) = line.split_once(':').unwrap();
            hdr.insert(key.to_ascii_lowercase(), val.trim().to_owned());
        }
        let mut buf = vec![0; hdr["content-length"].parse().unwrap()];
        rx.read_exact(&mut buf).await.unwrap();
        (conn, hdr, String::from_utf8(buf).unwrap())
    })
    .await
    .unwrap()
}

pub(super) async fn respond(mut conn: TcpStream, status: &str, ty: &str, body: &str) {
    let buf = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ty}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    conn.write_all(buf.as_bytes()).await.unwrap();
}

fn form(body: &str) -> BTreeMap<String, String> {
    form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect()
}

async fn login_browser(cli: &Cli, sock: &TcpListener, busy: bool) {
    let mut cmd = cli.cmd(["login", "openai-codex", "--no-browser"]);
    cmd.env("ION_OAUTH_ISSUER", url(sock));
    if !busy {
        cmd.env("ION_OAUTH_CALLBACK_PORT", "0");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut tx = child.stdin.take().unwrap();
    let mut rx = BufReader::new(child.stdout.take().unwrap());
    let mut err = child.stderr.take().unwrap();
    timeout(WAIT, async {
        let mut line = String::new();
        rx.read_line(&mut line).await.unwrap();
        assert_eq!(line.trim(), "Open this URL to sign in:");
        line.clear();
        rx.read_line(&mut line).await.unwrap();
        redacted(&line);
        let authorize = Url::parse(line.trim()).unwrap();
        assert_eq!(authorize.path(), "/oauth/authorize");
        assert_eq!(authorize.port(), sock.local_addr().unwrap().port().into());
        let q: BTreeMap<_, _> = authorize.query_pairs().into_owned().collect();
        assert_eq!(q["client_id"], CLIENT);
        let redirect = &q["redirect_uri"];
        if busy {
            assert_eq!(redirect, "http://localhost:1455/auth/callback");
        }
        let state = &q["state"];
        let callback = format!("{redirect}?code={CODE}&state={state}\n");
        tx.write_all(callback.as_bytes()).await.unwrap();
        // Keep the pipe open until exit so the login cannot depend on EOF.
        let (conn, hdr, body) = request(sock, "/oauth/token").await;
        assert_eq!(hdr["content-type"], "application/x-www-form-urlencoded");
        let fields = form(&body);
        assert_eq!(fields["grant_type"], "authorization_code");
        assert_eq!(fields["code"], CODE);
        assert_eq!(fields["redirect_uri"], *redirect);
        respond(
            conn,
            "200 OK",
            "application/json",
            &json!({"access_token":FIRST,"refresh_token":REFRESH}).to_string(),
        )
        .await;
        let mut text = String::new();
        let mut stderr = String::new();
        let (_, _, status) = tokio::join!(
            rx.read_to_string(&mut text),
            err.read_to_string(&mut stderr),
            child.wait()
        );
        redacted(&text);
        redacted(&stderr);
        for secret in [state, redirect, &fields["code_verifier"]] {
            assert!(!text.contains(secret) && !stderr.contains(secret));
        }
        assert!(status.unwrap().success(), "{stderr}");
        if busy {
            assert!(stderr.contains("Local callback port 1455 is busy"));
            assert!(stderr.contains("Paste the full callback URL"));
            assert!(stderr.contains("--device-auth"));
        }
        assert_eq!(text.trim(), "Signed in to openai-codex");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn api_key_login_refuses_plain_http_lan_before_reading_stdin() {
    let cli = Cli::new();
    cli.use_local("http://192.168.1.2/v1").await;
    let mut child = cli
        .cmd(["login", "local"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _stdin = child.stdin.take().unwrap();
    let out = timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("API key login requires HTTPS for non-loopback routes")
    );
    assert!(!cli.home().join("auth.json").exists());
}

#[tokio::test]
async fn busy_callback_port_keeps_registered_redirect_and_accepts_paste() {
    let _busy = match TcpListener::bind((Ipv4Addr::LOCALHOST, 1455)).await {
        Ok(sock) => Some(sock),
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => None,
        Err(err) => panic!("cannot occupy OAuth callback port: {err}"),
    };
    let cli = Cli::new();
    login_browser(&cli, &listen().await, true).await;
    assert!(cli.home().join("auth.json").is_file());
}

#[tokio::test]
async fn busy_callback_port_with_no_stdin_fails_promptly() {
    let busy = listen().await;
    let issuer = listen().await;
    let cli = Cli::new();
    let out = timeout(
        WAIT,
        cli.cmd(["login", "--no-browser"])
            .env("ION_OAUTH_ISSUER", url(&issuer))
            .env(
                "ION_OAUTH_CALLBACK_PORT",
                busy.local_addr().unwrap().port().to_string(),
            )
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        err.contains("No callback URL on stdin") && err.contains("--device-auth"),
        "{err}"
    );
    assert!(!cli.home().join("auth.json").exists());
}

pub(super) async fn login_device(cli: &Cli) {
    let sock = listen().await;
    let issuer = url(&sock);
    let mut cmd = cli.cmd(["login", "--device-auth"]);
    cmd.env("ION_OAUTH_ISSUER", &issuer);
    let (out, ()) = tokio::join!(run(&mut cmd), async {
        let (conn, _, body) = request(&sock, "/api/accounts/deviceauth/usercode").await;
        assert_eq!(decode(&body), json!({"client_id":CLIENT}));
        respond(
            conn,
            "200 OK",
            "application/json",
            &json!({"device_auth_id":DEVICE_ID,"user_code":"ONE-TIME","interval":1}).to_string(),
        )
        .await;
        let (conn, _, body) = request(&sock, "/api/accounts/deviceauth/token").await;
        assert_eq!(
            decode(&body),
            json!({"device_auth_id":DEVICE_ID,"user_code":"ONE-TIME"})
        );
        respond(conn, "403 Forbidden", "application/json", "pending").await;
        let (conn, _, _) = request(&sock, "/api/accounts/deviceauth/token").await;
        respond(conn, "200 OK", "application/json", &json!({"authorization_code":DEVICE_CODE,"code_verifier":DEVICE_VERIFIER,"code_challenge":"challenge"}).to_string()).await;
        let (conn, _, body) = request(&sock, "/oauth/token").await;
        let fields = form(&body);
        assert_eq!(fields["code"], DEVICE_CODE);
        assert_eq!(fields["code_verifier"], DEVICE_VERIFIER);
        assert_eq!(
            fields["redirect_uri"],
            format!("{issuer}/deviceauth/callback")
        );
        respond(
            conn,
            "200 OK",
            "application/json",
            &json!({"access_token":FIRST,"refresh_token":REFRESH}).to_string(),
        )
        .await;
    });
    assert_eq!(
        checked(out),
        format!("Open {issuer}/codex/device and enter code ONE-TIME\nSigned in to openai-codex\n")
    );
}

#[tokio::test]
async fn codex_native_search_refreshes_under_custody_and_publishes_only_sources() {
    let cli = Cli::new();
    let sock = listen().await;
    let issuer = url(&sock);
    login_browser(&cli, &sock, false).await;
    let mut cmd = cli.cmd([
        "--no-session",
        "-p",
        "look it up",
        "--model",
        "openai-codex/gpt-6.3-astra",
    ]);
    cmd.env("ION_OAUTH_ISSUER", &issuer)
        .env("ION_CODEX_ENDPOINT", format!("{issuer}/backend-api/codex"))
        .env("OPENAI_API_KEY", API_KEY);
    let (out, ()) = tokio::join!(run(&mut cmd), async {
        let (conn, headers, _) = request(&sock, "/backend-api/codex/responses").await;
        assert_eq!(headers["authorization"], format!("Bearer {FIRST}"));
        // Expire the token after inference but before tool dispatch.
        let file = cli.home().join("auth.json");
        let mut doc = decode(&fs::read_to_string(&file).unwrap());
        doc["openai_codex"]["expires_at"] = json!(1);
        fs::write(&file, doc.to_string()).unwrap();
        let args =
            json!({"query":"rust", "domains":{"include":["docs.org"], "exclude":["old.docs.org"]}});
        let event = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call", "call_id":"search-1", "name":"web_search", "arguments":args.to_string()}]}});
        respond(
            conn,
            "200 OK",
            "text/event-stream",
            &format!("data: {event}\n\n"),
        )
        .await;
        let (conn, _, body) = request(&sock, "/oauth/token").await;
        assert_eq!(form(&body)["refresh_token"], REFRESH);
        respond(
            conn,
            "200 OK",
            "application/json",
            &json!({"access_token":SECOND,"refresh_token":ROTATED}).to_string(),
        )
        .await;
        let (conn, headers, body) = request(&sock, "/backend-api/codex/alpha/search").await;
        assert_eq!(headers["authorization"], format!("Bearer {SECOND}"));
        assert_eq!(headers["chatgpt-account-id"], "cli-account");
        assert_eq!(headers["accept"], "application/json");
        assert_eq!(headers["originator"], "ion");
        redacted(&body);
        let body = decode(&body);
        assert_eq!(body["model"], "gpt-6.3-astra");
        assert_eq!(
            body["commands"],
            json!({"search_query":[{"q":"rust", "domains":["docs.org"]}]})
        );
        assert_eq!(
            body["settings"]["filters"],
            json!({"allowed_domains":["docs.org"], "blocked_domains":["old.docs.org"]})
        );
        let reply = json!({"output":"made up prose https://docs.org/K_(2).", "results":[{"url":"https://old.docs.org/"},{"url":"https://docs.org/a","snippet":"actual snippet","published_date":"2026-01-01"}], "usage":{"total_tokens":5}});
        respond(conn, "200 OK", "application/json", &reply.to_string()).await;
        let (conn, headers, body) = request(&sock, "/backend-api/codex/responses").await;
        assert_eq!(headers["authorization"], format!("Bearer {SECOND}"));
        redacted(&body);
        let result =
            decode(&body)["input"].as_array().unwrap().last().unwrap()["output"].to_string();
        for expected in [
            "Provider: openai-codex",
            "Applied: max_results, domains",
            "<https://docs.org/a>",
            "actual snippet",
            "2026-01-01",
            "total_tokens=5",
        ] {
            assert!(result.contains(expected), "{result}");
        }
        assert!(
            !result.contains("made up prose")
                && !result.contains("K_(2)")
                && !result.contains("old.docs.org")
        );
        respond(conn,"200 OK","text/event-stream", "data: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\ndata: {\"type\":\"response.done\",\"response\":{\"status\":\"completed\"}}\n\n").await;
    });
    assert_eq!(checked(out).trim(), "done");
}

#[tokio::test]
async fn codex_rpc_cannot_bypass_model_effort_preferences() {
    use ion_harness::config::{ConfigError, IonHome, Provider};
    let cli = Cli::new();
    let sock = listen().await;
    login_browser(&cli, &sock, false).await;
    let mut route = Provider::find("openai-codex")
        .unwrap()
        .route("gpt-6.3-astra");
    route.default_effort = Some(ion_ai::Effort::Medium);
    route.enabled_efforts = Some(vec![ion_ai::Effort::Medium, ion_ai::Effort::High]);
    IonHome::new(cli.home())
        .update_config::<_, ConfigError>(|cfg| {
            cfg.select_route(route);
            Ok(())
        })
        .unwrap();
    let mut rpc = Pipe::spawn(&cli, &["rpc", "--no-session"]);
    let set = |level| json!({"id":"set","cmd":"set_thinking","effort":level});
    assert_eq!(rpc.request(set("low")).await["type"], "error");
    assert_eq!(
        rpc.request(json!({"id":"status","cmd":"status"})).await["effort"],
        "medium"
    );
    assert_eq!(rpc.request(set("high")).await["type"], "thinking_set");
    rpc.finish().await;
}

#[tokio::test]
async fn login_refresh_device_relogin_offline_reports_and_logout() {
    let cli = Cli::new();
    let sock = listen().await;
    let issuer = url(&sock);
    checked(cli.run(&["use", "openai-codex", MODEL]).await);
    let config = cli.home().join("config.json");
    let saved = fs::read(&config).unwrap();
    login_browser(&cli, &sock, false).await;
    let out = run(cli
        .cmd(["models", "--json"])
        .env("ION_OAUTH_ISSUER", "https://invalid.example")
        .env("ION_CODEX_ENDPOINT", "https://invalid.example"))
    .await;
    let doc = decode(&checked(out));
    assert_eq!(doc["codex_auth"]["status"], "ready");
    assert_eq!(doc["codex_auth"]["detail"]["account_id"], "cli-account");

    assert!(checked(cli.run(&["models"]).await).contains("(subscription, CodexResponses)  ready"));
    // Select a catalog model that wasn't saved by "use" above. An API key
    // must not change either the initial route or the 401 retry.
    let mut cmd = cli.cmd([
        "--no-session",
        "-p",
        "hello",
        "--no-tools",
        "--model",
        "openai-codex/gpt-6.3-astra",
        "--thinking",
        "medium",
    ]);
    cmd.env("ION_OAUTH_ISSUER", &issuer)
        .env("ION_CODEX_ENDPOINT", format!("{issuer}/backend-api/codex"))
        .env("OPENAI_API_KEY", API_KEY);
    let (out, ()) = tokio::join!(run(&mut cmd), async {
        for (tok, status, ty, body) in [
            (FIRST, "401 Unauthorized", "application/json", json!({"error":{"message":FIRST}}).to_string()),
            (SECOND, "200 OK", "text/event-stream", "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Codex reply\"}\n\ndata: {\"type\":\"response.done\",\"response\":{\"status\":\"completed\",\"id\":\"reply\"}}\n\n".into()),
        ] {
            let (conn, hdr, req) = request(&sock, "/backend-api/codex/responses").await;
            assert_eq!(hdr["authorization"], format!("Bearer {tok}"));
            assert_eq!(hdr["chatgpt-account-id"], "cli-account");
            assert_eq!(hdr["originator"], "ion");
            assert_eq!(decode(&req)["model"], "gpt-6.3-astra");
            assert_eq!(decode(&req)["reasoning"]["effort"], "medium");
            respond(conn, status, ty, &body).await;
            if tok == FIRST {
                let (conn, _, body) = request(&sock, "/oauth/token").await;
                let fields = form(&body);
                assert_eq!(fields["grant_type"], "refresh_token");
                assert_eq!(fields["refresh_token"], REFRESH);
                respond(conn, "200 OK", "application/json", &json!({"access_token":SECOND,"refresh_token":ROTATED}).to_string()).await;
            }
        }
    });
    assert_eq!(checked(out).trim(), "Codex reply");
    assert_eq!(
        sock.into_std().unwrap().accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    login_device(&cli).await;
    assert_eq!(
        checked(cli.run(&["logout", "openai-codex"]).await).trim(),
        "Signed out of openai-codex"
    );
    assert!(!cli.home().join("auth.json").exists());
    assert_eq!(
        checked(cli.run(&["logout", "openai-codex"]).await).trim(),
        "Already signed out of openai-codex"
    );
    assert_eq!(fs::read(&config).unwrap(), saved);
    let doc = decode(&checked(cli.run(&["models", "--json"]).await));
    assert_eq!(doc["codex_auth"]["status"], "signed_out");
    let out = cli.run(&["--no-session", "-p", "hello"]).await;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let err = String::from_utf8_lossy(&out.stderr);
    redacted(&err);
    assert!(err.contains("run ion login"));
}

#[cfg(unix)]
#[tokio::test]
async fn signal_shutdown_drains_a_refresh_after_the_turn_settles() {
    use rustix::process::{Pid, Signal, kill_process};

    for sig in [Signal::INT, Signal::TERM] {
        let cli = Cli::new();
        let sock = listen().await;
        let issuer = url(&sock);
        checked(cli.run(&["use", "openai-codex", MODEL]).await);
        login_browser(&cli, &sock, false).await;
        let mut child = cli
            .cmd(["--no-session", "-p", "hello", "--no-tools", "--json"])
            .env("ION_OAUTH_ISSUER", &issuer)
            .env("ION_CODEX_ENDPOINT", format!("{issuer}/backend-api/codex"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut rx = BufReader::new(child.stdout.take().unwrap());
        let (conn, _, _) = request(&sock, "/backend-api/codex/responses").await;
        respond(conn, "401 Unauthorized", "application/json", "{}").await;
        let (refresh, _, body) = request(&sock, "/oauth/token").await;
        assert_eq!(form(&body)["refresh_token"], REFRESH);
        kill_process(
            Pid::from_raw(child.id().unwrap().try_into().unwrap()).unwrap(),
            sig,
        )
        .unwrap();
        timeout(WAIT, async {
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(rx.read_line(&mut line).await.unwrap(), 0);
                if decode(&line)["event"] == "turn_settled" {
                    assert_eq!(decode(&line)["outcome"], "Stopped");
                    break;
                }
            }
        })
        .await
        .unwrap();
        respond(
            refresh,
            "200 OK",
            "application/json",
            &json!({"access_token":SECOND,"refresh_token":ROTATED}).to_string(),
        )
        .await;
        let out = timeout(WAIT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.status.code(), Some(128 + sig.as_raw()));
        redacted(&String::from_utf8_lossy(&out.stderr));
        let doc = decode(&fs::read_to_string(cli.home().join("auth.json")).unwrap());
        assert_eq!(doc["openai_codex"]["refresh_token"], ROTATED);
        assert!(doc["openai_codex"]["refresh_in_flight"].is_null());
    }
}

#[tokio::test]
async fn reserved_routes_and_non_loopback_overrides_fail_closed() {
    let cli = Cli::new();
    for args in [
        &[
            "use",
            "openai-codex",
            MODEL,
            "--endpoint",
            "http://127.0.0.1:8080",
        ][..],
        &[
            "use",
            "openai-codex",
            MODEL,
            "--api-key-env",
            "OPENAI_API_KEY",
        ],
        &[
            "use",
            "openai-codex",
            MODEL,
            "--api-key-env",
            "OTHER_SECRET",
        ],
        &["use", "openai-codex", MODEL, "--wire", "responses"],
        &["use", "openai", MODEL, "--wire", "codex"],
        &["login", "openai"],
        &["logout", "bad/id"],
    ] {
        let out = cli.run(args).await;
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty());
    }
    assert!(!cli.home().join("auth.json").exists());
    assert!(!cli.home().join("config.json").exists());
    checked(
        cli.run(&["use", "openai-codex", MODEL, "--wire", "codex"])
            .await,
    );
    for (env, args) in [
        (
            "ION_OAUTH_ISSUER",
            &["login", "openai-codex", "--no-browser"][..],
        ),
        ("ION_CODEX_ENDPOINT", &["-p", "hello", "--no-session"][..]),
    ] {
        for url in [
            "https://localhost",
            "http://external.example/secret",
            "http://127.0.0.2",
            "http://localhost/?secret",
        ] {
            let out = run(cli.cmd(args).env(env, url)).await;
            assert!(!out.status.success());
            assert!(out.stdout.is_empty());
            let err = String::from_utf8(out.stderr).unwrap();
            assert!(err.contains(env) && err.contains("loopback"));
            assert!(!err.contains(url));
        }
    }
    let out = run(cli
        .cmd(["-p", "hello", "--no-session"])
        .env("OPENAI_API_KEY", API_KEY))
    .await;
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("run ion login"));
    assert!(!err.contains("OPENAI_API_KEY"));
    redacted(&err);
}
