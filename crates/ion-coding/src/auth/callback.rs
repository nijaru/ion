use std::{fmt, net::Ipv4Addr, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use url::Url;

use super::{AuthError, oauth_code};

const PATH: &str = "/auth/callback";
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const LIMIT: usize = 8192;

pub struct AuthorizationCode(pub(super) String);

impl fmt::Debug for AuthorizationCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthorizationCode").finish_non_exhaustive()
    }
}

pub fn parse_callback_url(
    input: &str,
    expected_port: u16,
    expected_state: &str,
) -> Result<AuthorizationCode, AuthError> {
    if input.len() > LIMIT {
        return Err(AuthError::Callback);
    }
    let input = input.trim();
    let rest = input.strip_prefix("http://").ok_or(AuthError::Callback)?;
    let (authority, path) = rest.split_once('/').ok_or(AuthError::Callback)?;
    let port = expected_port.to_string();
    let (host, actual_port) = authority.split_once(':').ok_or(AuthError::Callback)?;
    if !matches!(host, "localhost" | "127.0.0.1")
        || actual_port != port
        || path.split('?').next() != Some(&PATH[1..])
        || input.bytes().any(|b| b.is_ascii_control())
    {
        return Err(AuthError::Callback);
    }
    let url = Url::parse(input).map_err(|_| AuthError::Callback)?;
    if url.fragment().is_some() {
        return Err(AuthError::Callback);
    }
    let mut state = url.query_pairs().filter(|(name, _)| name == "state");
    if !state
        .next()
        .is_some_and(|(_, val)| !val.is_empty() && val == expected_state)
        || state.next().is_some()
    {
        return Err(AuthError::Callback);
    }
    let mut code = None;
    let mut err = None;
    for (name, val) in url.query_pairs() {
        match name.as_ref() {
            "code" if code.is_none() => code = Some(val),
            "error" if err.is_none() => err = Some(oauth_code(&val)),
            "code" | "error" => return Err(AuthError::Callback),
            _ => {}
        }
    }
    match (code, err) {
        (None, Some(err)) => Err(AuthError::Authorization(err)),
        (Some(code), None) if !code.trim().is_empty() => Ok(AuthorizationCode(code.into_owned())),
        _ => Err(AuthError::Callback),
    }
}

pub struct Callback {
    listener: TcpListener,
    port: u16,
}

impl Callback {
    pub async fn bind() -> Result<Self, AuthError> {
        match Self::bind_port(1455).await {
            Ok(out) => Ok(out),
            Err(_) => Self::bind_port(1457).await,
        }
    }

    pub async fn bind_port(port: u16) -> Result<Self, AuthError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .map_err(AuthError::Listen)?;
        let port = listener.local_addr().map_err(AuthError::Listen)?.port();
        Ok(Self { listener, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://localhost:{}{PATH}", self.port)
    }

    pub async fn wait(&self, expected_state: &str) -> Result<AuthorizationCode, AuthError> {
        loop {
            let (mut socket, _) = self.listener.accept().await.map_err(AuthError::Listen)?;
            let Ok(Some(target)) = timeout(IO_TIMEOUT, request_target(&mut socket)).await else {
                continue;
            };
            if target.split('?').next() != Some(PATH) {
                reply(&mut socket, "404 Not Found", "Not found.").await;
                continue;
            }
            let url = format!("http://localhost:{}{target}", self.port);
            let res = parse_callback_url(&url, self.port, expected_state);
            match res {
                Ok(_) => {
                    reply(
                        &mut socket,
                        "200 OK",
                        "Authorization received. Return to Ion.",
                    )
                    .await
                }
                Err(AuthError::Authorization(_)) => {
                    reply(
                        &mut socket,
                        "400 Bad Request",
                        "Authorization failed. Return to Ion.",
                    )
                    .await
                }
                Err(_) => {
                    reply(&mut socket, "400 Bad Request", "Invalid callback.").await;
                    continue;
                }
            }
            return res;
        }
    }
}

async fn request_target(socket: &mut TcpStream) -> Option<String> {
    let mut buf = [0; LIMIT];
    let mut n = 0;
    while n < buf.len() {
        let len = socket.read(&mut buf[n..]).await.ok()?;
        if len == 0 {
            break;
        }
        n += len;
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            let line = buf[..n].split(|&b| b == b'\n').next()?;
            let mut parts = std::str::from_utf8(line).ok()?.split_ascii_whitespace();
            return match (parts.next(), parts.next(), parts.next(), parts.next()) {
                (Some("GET"), Some(target), Some("HTTP/1.0" | "HTTP/1.1"), None) => {
                    Some(target.into())
                }
                _ => None,
            };
        }
    }
    None
}

async fn reply(socket: &mut TcpStream, status: &str, text: &str) {
    let body = format!("<!doctype html><meta charset=utf-8><title>Ion</title><p>{text}</p>");
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = timeout(IO_TIMEOUT, socket.write_all(resp.as_bytes())).await;
}
