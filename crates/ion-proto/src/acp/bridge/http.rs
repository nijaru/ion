//! One fixed-length JSON request per connection. Never reuse a socket with
//! unread bytes or accept ambiguous framing (including Transfer-Encoding).
use ::http::HeaderName;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};

const HEAD: usize = 16 * 1024;
const BODY: usize = 2 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(5);
const BAD: &str = "400 Bad Request";
const LARGE: &str = "413 Payload Too Large";
const AUTH: &str = "401 Unauthorized";

type Status = &'static str;

fn local(origin: &str) -> bool {
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let (host, rest) = if let Some(rest) = authority.strip_prefix("[::1]") {
        ("[::1]", rest)
    } else {
        authority.split_at(authority.find(':').unwrap_or(authority.len()))
    };
    (host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "[::1]"))
        && (rest.is_empty()
            || rest.strip_prefix(':').is_some_and(|port| {
                port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
            }))
}

async fn read(socket: &mut TcpStream, bearer: &str) -> Result<Vec<u8>, Status> {
    let mut input = BufReader::new(socket).take(HEAD as u64);
    let mut line = String::new();
    let mut auth = false;
    let mut origin = false;
    let mut length = None;
    let mut first = true;
    loop {
        line.clear();
        input.read_line(&mut line).await.map_err(|_| BAD)?;
        if input.limit() == 0 {
            return Err("431 Request Header Fields Too Large");
        }
        let line = line.strip_suffix("\r\n").ok_or(BAD)?;
        if first {
            first = false;
            let mut parts = line.split(' ');
            if parts.next() != Some("POST") {
                return Err("405 Method Not Allowed");
            }
            if parts.next() != Some("/mcp") {
                return Err("404 Not Found");
            }
            if parts.next() != Some("HTTP/1.1") || parts.next().is_some() {
                return Err(BAD);
            }
            continue;
        }
        if line.is_empty() {
            break;
        }
        let (key, value) = line.split_once(':').ok_or(BAD)?;
        let key = HeaderName::from_bytes(key.as_bytes()).map_err(|_| BAD)?;
        if value.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return Err(BAD);
        }
        let value = value.trim_matches([' ', '\t']);
        if key == "authorization" {
            if auth || !bool::from(value.as_bytes().ct_eq(bearer.as_bytes())) {
                return Err(AUTH);
            }
            auth = true;
        } else if key == "origin" {
            if origin || !local(value) {
                return Err("403 Forbidden");
            }
            origin = true;
        } else if key == "transfer-encoding" {
            return Err(BAD);
        } else if key == "content-length" {
            if length.is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(BAD);
            }
            length = Some(value.parse::<usize>().map_err(|_| LARGE)?);
        }
    }
    if !auth {
        return Err(AUTH);
    }
    let length = length.ok_or("411 Length Required")?;
    if length > BODY {
        return Err(LARGE);
    }
    let mut body = vec![0; length];
    input
        .into_inner()
        .read_exact(&mut body)
        .await
        .map_err(|_| BAD)?;
    Ok(body)
}

pub(super) async fn serve(
    mut socket: TcpStream,
    server: std::sync::Arc<super::Server>,
    turn: std::sync::Weak<super::Turn>,
) {
    let (status, body) = match timeout(DEADLINE, read(&mut socket, &server.bearer)).await {
        Err(_) => ("408 Request Timeout", String::new()),
        Ok(Err(status)) => (status, String::new()),
        Ok(Ok(body)) => match server.rpc(&body, turn.upgrade()).await {
            None => ("202 Accepted", String::new()),
            Some(reply) => ("200 OK", reply.to_string()),
        },
    };
    let extra = match status {
        AUTH => "WWW-Authenticate: Bearer\r\n",
        "405 Method Not Allowed" => "Allow: POST\r\n",
        _ => "",
    };
    let header = format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = timeout(DEADLINE, async {
        socket.write_all(header.as_bytes()).await?;
        socket.write_all(body.as_bytes()).await?;
        socket.shutdown().await
    })
    .await;
    if body.is_empty() && status != "202 Accepted" {
        // Closing with unread input can reset TCP before the client sees the
        // error. Send FIN first and briefly drain, never beyond one request.
        let mut input = socket.take((HEAD + BODY) as u64);
        let mut sink = tokio::io::sink();
        let _ = timeout(
            Duration::from_millis(100),
            tokio::io::copy(&mut input, &mut sink),
        )
        .await;
    }
}

#[test]
fn origin_is_an_exact_loopback_authority() {
    for origin in [
        "https://localhost",
        "http://LOCALHOST:8000",
        "http://127.0.0.1",
        "https://[::1]:9",
    ] {
        assert!(local(origin));
    }
    for origin in [
        "null",
        "file://localhost",
        "http://localhost:65536",
        "http://[::1].example",
        "https://127.0.0.1/",
        "http://user@localhost",
        "http://localhost https://other",
    ] {
        assert!(!local(origin));
    }
}
