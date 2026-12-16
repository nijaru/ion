#![allow(clippy::unwrap_used)]

mod auth {
    pub mod custody;
    pub mod flows;
    pub mod keys;
    pub mod provider;
}

use std::{collections::BTreeMap, fs, net::Ipv4Addr, path::PathBuf, time::Duration};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ion_harness::{
    auth::{AuthStore, LoginTokens, OAuthEndpoints, Pkce, parse_callback_url},
    config::IonHome,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(5);
const REFRESH: &str = "fixture-refresh-secret";
const CODE: &str = "fixture-authorization-code";
const ACCOUNT: &str = "account-fixture";

struct Server(TcpListener);

impl Server {
    async fn new() -> Self {
        Self(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap())
    }

    fn url(&self) -> String {
        format!("http://{}", self.0.local_addr().unwrap())
    }

    fn oauth(&self) -> OAuthEndpoints {
        OAuthEndpoints::new(&self.url(), "fixture-client").unwrap()
    }

    async fn accept(&self, path: &str) -> (TcpStream, HttpRequest) {
        timeout(WAIT, async {
            let (mut conn, _) = self.0.accept().await.unwrap();
            let mut rx = BufReader::new(&mut conn);
            let mut line = String::new();
            rx.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim(), format!("POST {path} HTTP/1.1"));
            let mut headers = BTreeMap::new();
            loop {
                line.clear();
                assert_ne!(rx.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let (key, val) = line.split_once(':').unwrap();
                headers.insert(key.to_ascii_lowercase(), val.trim().to_owned());
            }
            let mut buf = vec![0; headers["content-length"].parse().unwrap()];
            rx.read_exact(&mut buf).await.unwrap();
            (
                conn,
                HttpRequest {
                    headers,
                    body: String::from_utf8(buf).unwrap(),
                },
            )
        })
        .await
        .unwrap()
    }

    async fn exchange(&self, body: &Value) -> LoginTokens {
        let oauth = self.oauth();
        let pkce = Pkce::generate();
        let redirect = "http://localhost:1455/auth/callback";
        let code = parse_callback_url(
            &format!("{redirect}?code={CODE}&state={}", pkce.state()),
            1455,
            pkce.state(),
        )
        .ok()
        .unwrap();
        let (tok, ()) = tokio::join!(oauth.exchange(code, &pkce, redirect), async {
            let (conn, _) = self.accept("/oauth/token").await;
            respond(conn, "200 OK", "application/json", &body.to_string()).await;
        });
        tok.unwrap()
    }
}

struct HttpRequest {
    headers: BTreeMap<String, String>,
    body: String,
}

impl HttpRequest {
    fn form(&self) -> BTreeMap<String, String> {
        assert_eq!(
            self.headers["content-type"],
            "application/x-www-form-urlencoded"
        );
        url::form_urlencoded::parse(self.body.as_bytes())
            .into_owned()
            .collect()
    }
}

async fn respond(mut conn: TcpStream, status: &str, ty: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ty}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    conn.write_all(resp.as_bytes()).await.unwrap();
}

fn jwt(account: &str, id: &str) -> String {
    let payload = json!({"https://api.openai.com/auth": {"chatgpt_account_id": account}, "exp": 4_000_000_000u64, "jti": id});
    format!(
        "e30.{}.signature",
        URL_SAFE_NO_PAD.encode(payload.to_string())
    )
}

struct Home(TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn store(&self) -> AuthStore {
        AuthStore::new(IonHome::new(self.0.path().into()))
    }

    fn path(&self) -> PathBuf {
        self.0.path().join("auth.json")
    }

    fn record(&self) -> Value {
        serde_json::from_slice::<Value>(&fs::read(self.path()).unwrap()).unwrap()["openai_codex"]
            .clone()
    }

    async fn login(&self, server: &Server, id: &str, expires_in: u64) {
        let tok = server.exchange(&json!({"access_token": jwt(ACCOUNT, id), "refresh_token": REFRESH, "expires_in": expires_in})).await;
        self.store().save_login(tok).await.unwrap();
    }
}
