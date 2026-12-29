use super::{ToolError, failed, fetch::unsupported};
use encoding_rs::{Encoding, UTF_8};
use reqwest::{Client, Response, header};
use std::{net::IpAddr, sync::LazyLock};
use url::Url;

pub(super) fn client() -> reqwest::ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent(concat!("Ion/", env!("CARGO_PKG_VERSION")))
}

pub(super) async fn body(mut response: Response, max: usize) -> Result<Vec<u8>, ToolError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| failed("Incomplete response"))?
    {
        if chunk.len() > max - bytes.len() {
            return Err(failed(format!("Response exceeds {} MiB", max >> 20)));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(super) enum TextKind {
    Html,
    Markdown,
    Plain,
}

pub(super) struct TextResponse {
    pub kind: TextKind,
    pub content_type: String,
    pub bytes_read: usize,
    pub text: String,
}

pub(super) async fn text(response: Response, max: usize) -> Result<TextResponse, ToolError> {
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut parts = content_type.split(';');
    let mime = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let kind = match mime.as_str() {
        "text/html" | "application/xhtml+xml" => TextKind::Html,
        "text/markdown" | "text/x-markdown" => TextKind::Markdown,
        "application/json"
        | "application/xml"
        | "application/javascript"
        | "application/x-javascript"
        | "application/graphql" => TextKind::Plain,
        m if m.starts_with("text/")
            || (m.starts_with("application/") && (m.ends_with("+json") || m.ends_with("+xml"))) =>
        {
            TextKind::Plain
        }
        "application/pdf" | "application/x-pdf" => return Err(unsupported("PDF document")),
        m if m == "application/msword"
            || m.starts_with("application/vnd.openxmlformats-officedocument.")
            || m.starts_with("application/vnd.ms-")
            || m.starts_with("application/vnd.oasis.opendocument.") =>
        {
            return Err(unsupported("Office document"));
        }
        "application/octet-stream" | "" => TextKind::Plain,
        _ => return Err(unsupported("Binary or unsupported content")),
    };
    let charset = parts.find_map(|part| {
        let (key, value) = part.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches(['"', '\'']).as_bytes())
    });
    let bytes = body(response, max).await?;
    if bytes.trim_ascii_start().starts_with(b"%PDF-") {
        return Err(unsupported("PDF document"));
    }
    if bytes.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1")
        || (bytes.starts_with(b"PK\x03\x04")
            && bytes[..bytes.len().min(4096)]
                .windows(19)
                .any(|s| s == b"[Content_Types].xml"))
    {
        return Err(unsupported("Office document"));
    }
    if mime.is_empty() || mime == "application/octet-stream" || bytes.starts_with(b"PK\x03\x04") {
        return Err(unsupported("Binary or unsupported content"));
    }
    let charset = charset.or_else(|| match kind {
        TextKind::Html => html_charset(&bytes),
        _ => None,
    });
    let encoding = charset.and_then(Encoding::for_label).unwrap_or(UTF_8);
    let text = encoding.decode(&bytes).0.into_owned();
    // Check decoded text so UTF-16 pages are not mistaken for binary data.
    let prefix = &text.as_bytes()[..text.len().min(4096)];
    if prefix.iter().filter(|&&b| b == 0).count() * 16 > prefix.len() {
        return Err(unsupported("Binary content"));
    }
    Ok(TextResponse {
        kind,
        content_type,
        bytes_read: bytes.len(),
        text,
    })
}

// Search only the ASCII-compatible prefix, before decoding the response. This
// covers both <meta charset> and the older http-equiv content declaration.
fn html_charset(bytes: &[u8]) -> Option<&[u8]> {
    static META: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
        regex::bytes::Regex::new(r#"(?i-u)<meta\s[^>]*?\bcharset\s*=\s*["']?([^"'\s/>;]+)"#)
            .unwrap_or_else(|_| unreachable!())
    });
    Some(
        META.captures(&bytes[..bytes.len().min(2048)])?
            .get(1)?
            .as_bytes(),
    )
}

pub(super) const MAX_URL_CHARS: usize = 8_192;

pub(super) fn public_url(raw: &str) -> Result<Url, ToolError> {
    let bad = || {
        ToolError::InvalidArgs(
            "Expected a public HTTP(S) URL without credentials or custom ports".into(),
        )
    };
    if raw.chars().nth(MAX_URL_CHARS).is_some() || raw.chars().any(char::is_control) {
        return Err(bad());
    }
    let mut url = Url::parse(raw).map_err(|_| bad())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err(bad());
    }
    // Validate the same canonical host the client will connect to. Removing
    // a trailing dot can change how a numeric hostname is parsed.
    if let Some(host) = url
        .domain()
        .and_then(|h| h.strip_suffix('.'))
        .map(str::to_owned)
    {
        if host.ends_with('.') {
            return Err(bad());
        }
        url.set_host(Some(&host)).map_err(|_| bad())?;
    }
    match url.host().ok_or_else(bad)? {
        url::Host::Domain(host) => {
            if !host.contains('.')
                || [".local", ".localhost", ".internal", ".home.arpa"]
                    .iter()
                    .any(|suffix| host.ends_with(suffix))
            {
                return Err(bad());
            }
        }
        url::Host::Ipv4(ip) if !public(ip.into()) => return Err(bad()),
        url::Host::Ipv6(ip) if !public(ip.into()) => return Err(bad()),
        _ => {}
    }
    url.set_fragment(None);
    // A serialized (percent-encoded) URL must itself be valid continuation input.
    if url.as_str().len() > MAX_URL_CHARS {
        return Err(bad());
    }
    Ok(url)
}

fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_documentation()
                && !matches!(
                    v.octets(),
                    [0 | 224.., ..]
                        | [100, 64..=127, ..]
                        | [192, 0, 0, _]
                        | [192, 88, 99, _]
                        | [198, 18..=19, ..]
                )
        }
        IpAddr::V6(v) => {
            matches!(v.segments(), [0x2000..=0x3fff, ..])
                && !matches!(
                    v.segments(),
                    [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002 | 0x3fff, ..]
                )
        }
    }
}

pub(super) async fn public_client(url: &Url) -> Result<Client, ToolError> {
    let mut builder = client();
    if let Some(host) = url.domain() {
        // Pin the validated answers for this hop. A second resolution at connect
        // time could return an entirely different address.
        let addrs: Vec<_> = tokio::net::lookup_host((
            host,
            url.port_or_known_default()
                .ok_or_else(|| failed("Missing port"))?,
        ))
        .await
        .map_err(|_| failed("Cannot resolve host"))?
        .collect();
        if addrs.is_empty() || addrs.iter().any(|addr| !public(addr.ip())) {
            return Err(ToolError::Denied(
                "Only public addresses are allowed".into(),
            ));
        }
        builder = builder.resolve_to_addrs(host, &addrs);
    }
    builder
        .build()
        .map_err(|_| failed("Cannot initialize HTTP"))
}

pub(super) async fn get(url: &Url, prefer_html: bool) -> Result<Response, ToolError> {
    public_client(url).await?
        .get(url.clone())
        .header(
            header::ACCEPT,
            if prefer_html { "text/html, application/xhtml+xml;q=0.9" } else { "text/markdown, text/html;q=0.9, text/plain;q=0.8, application/json;q=0.7, application/xml;q=0.6, */*;q=0.1" },
        )
        .send()
        .await
        .map_err(|_| failed("Public URL request failed"))
}
