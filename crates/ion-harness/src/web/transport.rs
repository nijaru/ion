use super::{ToolError, failed};
use reqwest::{Client, Response, header};
use std::net::IpAddr;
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

pub(super) fn public_url(raw: &str) -> Result<Url, ToolError> {
    let bad = || {
        ToolError::InvalidArgs(
            "Expected a public HTTP(S) URL without credentials or custom ports".into(),
        )
    };
    if raw.len() > 4096 || raw.chars().any(char::is_control) {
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
    if url.as_str().len() > 4096 {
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

pub(super) async fn get(url: &Url, raw_html: bool) -> Result<Response, ToolError> {
    public_client(url).await?
        .get(url.clone())
        .header(
            header::ACCEPT,
            if raw_html { "text/html, application/xhtml+xml;q=0.9" } else { "text/markdown, text/html;q=0.9, text/plain;q=0.8, application/json;q=0.7, application/xml;q=0.6, */*;q=0.1" },
        )
        .send()
        .await
        .map_err(|_| failed("Public URL request failed"))
}
