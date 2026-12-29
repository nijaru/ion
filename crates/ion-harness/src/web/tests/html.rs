use super::super::{
    fetch::{Format, MAX_BODY, Request as Fetch},
    transport::body,
};
use super::*;
use url::Url;
#[test]
fn only_public_destinations() {
    for url in [
        "file:///tmp/a",
        "http://localhost",
        "https://u:p@example.org",
        "http://127.1",
        "https://127.0.0.1..",
        "https://localhost.",
        "http://10.0.0.1",
        "http://169.254.169.254",
        "http://[::1]",
        "http://[::ffff:127.0.0.1]",
        "http://[fc00::1]",
        "https://example.org:8443",
    ] {
        assert!(public_url(url).is_err(), "{url}");
    }
    assert!(public_url("https://docs.example.org/guide#usage").is_ok());
}

fn input() -> Fetch {
    Fetch {
        url: "https://docs.example.org/start".into(),
        offset: 0,
        limit: None,
        snapshot_id: None,
        format: None,
        find: None,
        readable: None,
    }
}
async fn fetch_with(
    r: Fetch,
    cap: usize,
    mut request: impl AsyncFnMut(&Url) -> Result<Response, ToolError>,
) -> Result<ToolOutput, ToolError> {
    super::super::fetch::Fetch::default()
        .run(r, &ctx(cap), async |url, _| request(url).await)
        .await
}
fn redirect(to: &str) -> Response {
    http::Response::builder()
        .status(302)
        .header("location", to)
        .body("")
        .unwrap()
        .into()
}

#[tokio::test]
async fn redirects_are_checked_before_connect_and_html_is_readable() {
    for destination in [
        "http://example.org/",
        "https://127.0.0.1/",
        "https://user@example.org/",
    ] {
        let mut calls = 0;
        let out = fetch_with(input(), 4096, async |_| {
            calls += 1;
            Ok(redirect(destination))
        })
        .await;
        assert!(out.is_err());
        assert_eq!(calls, 1);
    }
    let out = fetch_with(input(), 4096, async |url| {
        if url.path() == "/start" {
            return Ok(redirect("/guide"));
        }
        Ok(http::Response::builder()
            .header("content-type", "text/html; charset=utf-8")
            .body("<script>ignore()</script><h1>Guide</h1><p>one &amp; two</p>")
            .unwrap()
            .into())
    })
    .await
    .unwrap();
    assert!(
        out.model_view
            .contains("Source: https://docs.example.org/start")
    );
    assert!(
        out.model_view
            .contains("Final URL: https://docs.example.org/guide")
    );
    assert!(out.model_view.contains("one & two"));
    assert!(!out.model_view.contains("ignore()"));
    let large = http::Response::new(vec![b'a'; MAX_BODY + 1]);
    assert!(body(large.into(), MAX_BODY).await.is_err());
}

async fn html(source: &'static str) -> Result<ToolOutput, ToolError> {
    fetch_with(input(), 4096, async |url| {
        if url.path() == "/start" {
            return Ok(redirect("/guide/install/"));
        }
        Ok(http::Response::builder()
            .header("content-type", "text/html")
            .body(source)
            .unwrap()
            .into())
    })
    .await
}

#[tokio::test]
async fn fetch_respects_document_base_and_keeps_link_fragments() {
    let out = html(r#"<base href="/manual/"><main><a href="cli#flags">Options</a></main>"#)
        .await
        .unwrap();
    assert!(
        out.model_view
            .contains("https://docs.example.org/manual/cli#flags"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn fetch_keeps_sibling_examples_and_resolves_links_after_redirects() {
    let out = html(
        r#"<nav>Menu noise</nav><main>
        <article><h1>Install</h1><pre><span>run</span>
  command</pre></article>
        <article><a href="../api">Reference</a>
        <table><thead><tr><th>Flag</th><th>Default</th></tr></thead>
        <tbody><tr><th scope="row">jobs</th><td>4</td></tr>
        <tr><td><code>-j</code></td><td>4</td></tr></tbody>
        <tfoot><tr><td>Total</td><td>4</td></tr></tfoot></table>
        <pre class="language-ts"><code class="highlight">run()</code></pre></article>
        </main><footer>Page noise</footer>"#,
    )
    .await
    .unwrap();
    let text = out.model_view;
    for expected in [
        "Extraction: html-main",
        "# Install",
        "```\nrun\n  command\n```",
        "| Flag | Default |\n| ---- | ------- |\n| jobs | 4 |\n| `-j` | 4 |\n| Total | 4 |",
        "```ts\nrun()\n```",
        "[Reference](https://docs.example.org/guide/api)",
    ] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    assert!(
        !text.contains("noise") && !text.contains("Warning:"),
        "{text}"
    );
}

#[tokio::test]
async fn fetch_omits_inactive_text() {
    let out = html("<p>First</p><template>NOISE</template><div hidden>NOISE</div><img hidden src='image' alt='NOISE'><span aria-hidden=true>NOISE</span><p>Last</p>").await.unwrap();
    let text = out.model_view;
    assert!(
        text.contains("First") && text.contains("Last") && !text.contains("NOISE"),
        "{text}"
    );
}

#[tokio::test]
async fn empty_main_falls_back_to_visible_siblings() {
    let out = html("<main><script>load()</script></main><aside>noise</aside><article>Offline instructions</article>")
        .await
        .unwrap();
    assert!(
        out.model_view.contains("Offline instructions")
            && out.model_view.contains("Extraction: html-article")
            && !out.model_view.contains("noise"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn fetch_rejects_script_only_html_except_explicit_raw() {
    let shell = "<title>Shell</title><body><script>load()</script></body>";
    for format in [Format::Html, Format::Text, Format::Markdown] {
        for readable in [true, false] {
            let mut r = input();
            r.format = Some(format);
            r.readable = Some(readable);
            let result = fetch_with(r, 4096, async |_| {
                Ok(http::Response::builder()
                    .header("content-type", "text/html")
                    .body(shell)
                    .unwrap()
                    .into())
            })
            .await;
            if format == Format::Html && !readable {
                let view = result.unwrap().model_view;
                assert!(view.contains("Extraction: raw") && view.contains("Title: Shell"));
                assert!(view.ends_with(shell));
            } else {
                assert!(result.is_err(), "{} {readable}: {result:?}", format.label());
            }
        }
    }
}

#[tokio::test]
async fn fetch_decodes_http_and_meta_charsets_before_html_conversion() {
    for (mime, bytes) in [
        ("text/plain; Charset = \"iso-8859-1\"", &b"caf\xe9"[..]),
        ("text/html", b"<META charset='ISO-8859-1'><main>caf\xe9</main>"),
        ("application/xhtml+xml", b"<meta http-equiv='Content-Type' content='text/html; charset=windows-1252'><main>caf\xe9</main>"),
        ("text/html; charset=utf-8", "<meta charset=iso-8859-1><main>café</main>".as_bytes()),
    ] {
        let view = fetch_with(input(), 4096, async |_| {
            Ok(http::Response::builder().header("content-type", mime).body(bytes).unwrap().into())
        }).await.unwrap().model_view;
        assert!(view.ends_with("café"), "{view}");
        assert!(view.contains(&format!("Bytes read: {} · Total extracted bytes: 5", bytes.len())), "{view}");
    }
}
