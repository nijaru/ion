use super::super::{
    fetch::{MAX_BODY, Request as Fetch},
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
        <tbody><tr><th scope="row">jobs</th><td>4</td></tr></tbody>
        <tfoot><tr><td>Total</td><td>4</td></tr></tfoot></table></article>
        </main><footer>Page noise</footer>"#,
    )
    .await
    .unwrap();
    let text = out.model_view;
    for expected in [
        "Install",
        "run\n  command",
        "Flag",
        "Default",
        "jobs",
        "Total",
        "https://docs.example.org/guide/api",
    ] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    assert!(!text.contains("noise"), "{text}");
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
    let out = html("<main><script>load()</script></main><article>Offline instructions</article>")
        .await
        .unwrap();
    assert!(
        out.model_view.contains("Offline instructions"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn fetch_rejects_script_only_html() {
    let shell = html("<title>Shell</title><body><script>load()</script></body>").await;
    assert!(shell.is_err(), "{shell:?}");
}
