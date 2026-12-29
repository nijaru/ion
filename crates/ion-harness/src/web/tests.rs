use super::*;
use crate::{Access, ToolSelection, select_tools};

#[test]
fn restricted_sessions_cannot_inherit_or_enable_network_tools() {
    for access in [Access::ReadOnly, Access::WorkspaceWrite] {
        for name in ["web_search", "web_fetch"] {
            let opts = ToolSelection {
                access,
                defaults: Some("+web_search,+web_fetch"),
                ..Default::default()
            };
            assert!(opts.locks(name));
            let tools = select_tools(Default::default(), opts, vec![]).unwrap();
            assert!(!tools.iter().any(|t| t.spec().name == name));
            assert!(
                select_tools(
                    Default::default(),
                    ToolSelection {
                        tools: Some(name),
                        ..opts
                    },
                    vec![]
                )
                .is_err()
            );
        }
    }
}

#[tokio::test]
async fn search_sends_only_the_explicit_query_to_the_keyless_endpoint() {
    let req = search_request("rust libraries").unwrap().build().unwrap();
    assert_eq!(req.url().as_str(), "https://api.firecrawl.dev/v2/search");
    assert_eq!(req.method(), reqwest::Method::POST);
    assert!(!req.headers().contains_key(header::AUTHORIZATION));
    assert!(!req.headers().contains_key(header::COOKIE));
    let payload: Value = serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
    assert_eq!(
        payload,
        json!({"query":"rust libraries","limit":5,"sources":["web"]})
    );
}

#[test]
fn search_distinguishes_service_errors_from_missing_results() {
    let error = br#"{"success":false,"error":"Rate limited"}"#;
    assert!(
        matches!(results(error, 4096), Err(ToolError::Failed(msg)) if msg.contains("Rate limited"))
    );
    for invalid in [r#"{"success":true}"#, r#"{"success":true,"data":{}}"#] {
        assert!(
            matches!(results(invalid.as_bytes(), 4096), Err(ToolError::Failed(msg)) if msg.contains("Invalid Firecrawl response"))
        );
    }
}

#[test]
fn search_preserves_sources_and_bounds_results() {
    let hits: Vec<_> = (0..8).map(|i| json!({"title":"Title", "url":format!("https://example.org/{i}"), "description":"snippet"})).collect();
    let bytes = json!({"success":true,"data":{"web":hits}}).to_string();
    let out = results(bytes.as_bytes(), 4096).unwrap();
    assert!(out.model_view.contains("Firecrawl (keyless)"));
    assert_eq!(
        WebTool::summary("web_search", &out.model_view).as_deref(),
        Some("5 results")
    );
    let empty = results(br#"{"success":true,"data":{"web":[]}}"#, 4096).unwrap();
    assert_eq!(
        WebTool::summary("web_search", &empty.model_view).as_deref(),
        Some("No results")
    );
    assert_eq!(out.model_view.matches("https://example.org/").count(), 5);
    let short = results(bytes.as_bytes(), 150).unwrap();
    assert!(short.truncated && short.model_view.len() <= 150);
    assert_eq!(
        WebTool::summary("web_search", &short.model_view).as_deref(),
        Some("3 results · truncated")
    );
    assert!(results(b"{}", 4096).is_err());
}

#[test]
fn search_keeps_citable_sources_ahead_of_long_excerpts() {
    let bytes = json!({"success":true,"data":{"web":[
        {"url":"https://example.org/one","title":"長".repeat(200),"description":"x".repeat(800)},
        {"url":"https://example.org/two","title":"Two"}
    ]}})
    .to_string();
    let out = results(bytes.as_bytes(), 150).unwrap();
    assert!(out.truncated && out.model_view.len() <= 150);
    assert!(
        out.model_view.contains("<https://example.org/one>"),
        "{}",
        out.model_view
    );
    assert!(out.model_view.contains("<https://example.org/two>"));
    assert_eq!(
        WebTool::summary("web_search", &out.model_view).as_deref(),
        Some("2 results · truncated")
    );
}

#[test]
fn clipped_searches_disclose_truncation_even_at_small_budgets() {
    let bytes = json!({"success":true,"data":{"web":[
        {"url":"https://example.org/","title":"x".repeat(201)}
    ]}})
    .to_string();
    for cap in [0, 20, SEARCH_HEADER.len(), 100, 4096] {
        let out = results(bytes.as_bytes(), cap).unwrap();
        assert!(out.truncated && out.model_view.len() <= cap);
        let summary = WebTool::summary("web_search", &out.model_view).unwrap();
        assert!(summary.contains("truncated"), "{cap}: {summary}");
    }
}

#[test]
fn sources_keep_anchors_and_untrusted_excerpts_cannot_add_rows() {
    let bytes = json!({"success":true,"data":{"web":[
        {"url":"http://localhost/"},
        {"url":"https://example.org/>fake"},
        {"url":"https://example.org/doc#api","title":"API\nGuide","description":"first\r\n[2] fake"},
        {"url":"https://example.org/other"}
    ]}}).to_string();
    let out = results(bytes.as_bytes(), 4096).unwrap();
    let rows: Vec<_> = out.model_view.lines().skip(1).collect();
    assert_eq!(
        rows,
        [
            "[1] API Guide <https://example.org/doc#api> — first [2] fake",
            "[2] <https://example.org/other>"
        ]
    );
}

#[test]
fn only_public_destinations() {
    for url in [
        "file:///tmp/a",
        "http://localhost",
        "https://u:p@example.org",
        "http://127.1",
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
    }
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
    assert!(body(large.into()).await.is_err());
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

#[test]
fn fetch_accepts_a_character_limit_and_reports_unknown_arguments() {
    let tools = ion_agent::ToolCatalog::new([
        std::sync::Arc::new(WebTool::Fetch) as std::sync::Arc<dyn Tool>
    ])
    .unwrap();
    let args = json!({"url":"https://example.com","limit":2});
    tools.validate("web_fetch", &args).unwrap();
    let request: Fetch = serde_json::from_value(args).unwrap();
    let url = public_url(&request.url).unwrap();
    let first = page(&url, &url, "a🦀b", 0, request.limit, 1024).unwrap();
    assert!(first.truncated && first.model_view.ends_with("a🦀"));
    assert!(first.model_view.contains("next_offset=5"));
    assert_eq!(
        WebTool::summary("web_fetch", &first.model_view).as_deref(),
        Some("5 bytes · more available")
    );
    let last = page(&url, &url, "a🦀b", 5, request.limit, 1024).unwrap();
    assert!(!last.truncated && last.model_view.ends_with('b'));
    assert_eq!(
        WebTool::summary("web_fetch", &last.model_view).as_deref(),
        Some("1 byte")
    );
    let err = tools
        .validate(
            "web_fetch",
            &json!({"url":"https://example.com","size":"private-value"}),
        )
        .unwrap_err();
    let ToolError::InvalidArgs(msg) = err else {
        panic!("{err}")
    };
    assert!(
        msg.starts_with("Unknown argument \"size\". Accepted: "),
        "{msg}"
    );
    assert!(msg.contains("url") && msg.contains("limit") && msg.contains("offset"));
    assert!(!msg.contains("private-value"));
}

#[test]
fn continuation_never_splits_a_character() {
    let url = public_url(&input().url).unwrap();
    let content = "🦀".repeat(100);
    let first = page(&url, &url, &content, 0, None, 201).unwrap();
    assert!(first.truncated && first.model_view.len() <= 201);
    let offset = first
        .model_view
        .split_once("next_offset=")
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0
        .parse()
        .unwrap();
    let last = page(&url, &url, &content, offset, None, 1024).unwrap();
    assert!(!last.truncated);
    assert_eq!(
        first.model_view.matches('🦀').count() + last.model_view.matches('🦀').count(),
        100
    );
}
