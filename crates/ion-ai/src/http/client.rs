use std::error::Error;

use reqwest::{Client, ClientBuilder};
use rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs};

/// Builds a client using platform trust first, with bundled roots for hosts without a CA store.
/// The builder configuration can run twice. Leave TLS settings to this helper.
pub fn build_client(
    configure: impl Fn(ClientBuilder) -> ClientBuilder,
) -> Result<Client, reqwest::Error> {
    match configure(Client::builder()).build() {
        Err(err) if err.is_builder() => {
            let cfg = ClientConfig::builder_with_provider(aws_lc_rs::default_provider().into())
                .with_safe_default_protocol_versions()
                .map_err(|_| err)?;
            let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let mut tls = cfg.with_root_certificates(roots).with_no_client_auth();
            // reqwest leaves ALPN untouched for preconfigured TLS. Ion enables HTTP/1.1.
            tls.alpn_protocols = vec![b"http/1.1".to_vec()];
            configure(Client::builder())
                .tls_backend_preconfigured(tls)
                .build()
        }
        out => out,
    }
}

/// Formats transport causes without URLs. Callers should redact any configured credentials.
pub fn format_transport_error(err: reqwest::Error) -> String {
    let err = err.without_url();
    let mut out = redact_urls(&err.to_string());
    let mut next = err.source();
    while let Some(err) = next {
        let msg = err.to_string();
        let url = err
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::url);
        let msg = redact_urls(
            url.and_then(|url| msg.strip_suffix(&format!(" for url ({url})")))
                .unwrap_or(&msg),
        );
        if !msg.is_empty()
            && out != msg
            && !out
                .strip_suffix(&msg)
                .is_some_and(|prefix| prefix.ends_with(": "))
        {
            out.push_str(": ");
            out.push_str(&msg);
        }
        next = err.source();
    }
    out
}

fn redact_urls(msg: &str) -> String {
    let mut out = String::new();
    // Sources can embed URLs directly instead of attaching them to reqwest errors.
    for part in msg.split_inclusive(char::is_whitespace) {
        if part.contains("://") {
            out.push_str("[redacted URL]");
            out.push_str(&part[part.trim_end().len()..]);
        } else {
            out.push_str(part);
        }
    }
    out
}
