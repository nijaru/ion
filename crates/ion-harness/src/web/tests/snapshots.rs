use super::super::fetch::{Fetch, Request};
use super::*;
pub(super) const URL: &str = "https://example.org/start";
pub(super) fn cursor(output: &ToolOutput) -> Value {
    serde_json::from_str(
        output
            .model_view
            .lines()
            .find_map(|s| s.strip_prefix("Continue with web_fetch: "))
            .unwrap(),
    )
    .unwrap()
}
async fn fetch(
    tool: &Fetch,
    input: Value,
    mime: &'static str,
    body: String,
    cap: usize,
) -> Result<ToolOutput, ToolError> {
    let request: Request = serde_json::from_value(input).unwrap();
    tool.run(request, &ctx(cap), async |_, raw| {
        if raw {
            assert_eq!(mime, "text/html");
        }
        Ok(http::Response::builder()
            .header("content-type", mime)
            .body(body.clone())
            .unwrap()
            .into())
    })
    .await
}
pub(super) async fn page(tool: &Fetch, input: Value) -> Result<ToolOutput, ToolError> {
    tool.run(
        serde_json::from_value(input).unwrap(),
        &ctx(48000),
        async |_, _| panic!("snapshot must never refetch"),
    )
    .await
}
#[tokio::test]
async fn full_length_urls_round_trip_through_the_fetch_schema_and_cursor() {
    let catalog = ToolCatalog::new([WebTools::default().fetch()]).unwrap();
    let tool = Fetch::default();
    let url = format!("{URL}{}", "a".repeat(8192 - URL.len()));
    let args = json!({"url":url,"limit":1});
    catalog.validate("web_fetch", &args).unwrap();
    let first = fetch(&tool, args, "text/plain", "ab".into(), 48000)
        .await
        .unwrap();
    let next = cursor(&first);
    assert_eq!(next["url"], url);
    catalog.validate("web_fetch", &next).unwrap();
    assert!(page(&tool, next).await.unwrap().model_view.ends_with('b'));
    let long = format!("{url}a");
    assert!(catalog.validate("web_fetch", &json!({"url":long})).is_err());
    assert!(public_url(&long).is_err());
    // The input fits but percent encoding would make its cursor unusable.
    assert!(public_url(&format!("{}é", &url[..8191])).is_err());
}

#[tokio::test(start_paused = true)]
async fn exact_byte_cursor_never_refetches_or_splits_unicode() {
    let tool = Fetch::default();
    let out = fetch(
        &tool,
        json!({"url":URL,"limit":2}),
        "text/markdown",
        "a🦀b".into(),
        1024,
    )
    .await
    .unwrap();
    assert!(out.truncated && out.model_view.ends_with("a🦀"));
    assert_eq!(
        out.evidence.preview(),
        Some("200 OK · Markdown · 0ms · more available")
    );
    let mut next = cursor(&out);
    assert_eq!(next["offset"], 5);
    assert_eq!(next["limit"], 2);
    let last = page(&tool, next.clone()).await.unwrap();
    assert!(!last.truncated && last.model_view.ends_with('b'));
    assert!(page(&Fetch::default(), next.clone()).await.is_err());
    next["offset"] = json!(2);
    assert!(page(&tool, next).await.is_err());
    let out = fetch(
        &tool,
        json!({"url":URL}),
        "text/plain",
        "🦀".repeat(20000),
        48000,
    )
    .await
    .unwrap();
    assert!(out.model_view.len() <= 48000);
    let first = out.model_view.matches('🦀').count();
    let next = cursor(&out);
    assert_eq!(next["offset"], first * 4);
    assert_eq!(first, 8000);
    assert!(
        fetch(&tool, json!({"url":URL}), "text/plain", "🦀".into(), 10)
            .await
            .is_err()
    );
}
#[tokio::test]
async fn snapshot_binds_original_url_and_explicit_controls_with_absolute_expiry() {
    let tool = Fetch::default();
    let args =
        json!({"url":"https://EXAMPLE.org/start#top","limit":3,"format":"html","readable":false});
    let first = tool
        .run(
            serde_json::from_value(args).unwrap(),
            &ctx(2048),
            async |url, raw| {
                assert!(raw);
                if url.path() == "/start" {
                    return Ok(http::Response::builder()
                        .status(302)
                        .header("location", "/final")
                        .body("")
                        .unwrap()
                        .into());
                }
                Ok(http::Response::builder()
                    .header("content-type", "text/html")
                    .body("<p>Body</p>")
                    .unwrap()
                    .into())
            },
        )
        .await
        .unwrap();
    // A paused clock can jump to the deadline while another test holds
    // the shared HTML parser permit. Only expiry needs virtual time.
    tokio::time::pause();
    let mut next = cursor(&first);
    assert_eq!(next["url"], URL);
    for (field, value) in [
        ("url", json!("https://example.org/final")),
        ("format", json!("markdown")),
        ("readable", json!(true)),
    ] {
        let mut bad = next.clone();
        bad[field] = value;
        assert!(page(&tool, bad).await.is_err())
    }
    next["limit"] = json!(40);
    advance(Duration::from_secs(899)).await;
    assert!(
        page(&tool, next.clone())
            .await
            .unwrap()
            .model_view
            .ends_with("Body</p>")
    );
    advance(Duration::from_secs(1)).await;
    assert!(page(&tool, next).await.is_err());
}
#[tokio::test(start_paused = true)]
async fn fifo_and_memory_bound_are_independent() {
    for (n, size) in [(8, 10), (3, 5 << 20)] {
        let tool = Fetch::default();
        let mut pages = vec![];
        for _ in 0..n {
            pages.push(cursor(
                &fetch(
                    &tool,
                    json!({"url":URL,"limit":1}),
                    "text/plain",
                    "a".repeat(size),
                    1024,
                )
                .await
                .unwrap(),
            ));
        }
        page(&tool, pages[0].clone()).await.unwrap();
        fetch(
            &tool,
            json!({"url":URL}),
            "text/plain",
            "x".repeat(size),
            1024,
        )
        .await
        .unwrap();
        assert!(page(&tool, pages[0].clone()).await.is_err());
        page(&tool, pages[1].clone()).await.unwrap();
    }
}
#[tokio::test(start_paused = true)]
async fn literal_find_uses_source_offsets_merges_nearby_hits_and_ignores_fenced_headings() {
    let tool = Fetch::default();
    let source = format!(
        "# Title\n```\n# Fake\n```\n## Rust\n{}",
        format!("🦀DoC.* doc.*{}\n", "-".repeat(1100)).repeat(12)
    );
    let first = fetch(
        &tool,
        json!({"url":URL,"limit":4}),
        "text/markdown",
        source.clone(),
        48000,
    )
    .await
    .unwrap();
    assert!(first.model_view.contains("@0 # Title") && !first.model_view.contains("Fake"));
    let mut req = cursor(&first);
    req["offset"] = json!(0);
    req["limit"] = json!(8000);
    req["find"] = json!("doc.*");
    let hits = page(&tool, req).await.unwrap();
    assert!(hits.model_view.contains("[@0 ## Rust]"));
    assert!(hits.model_view.matches("[@").count() <= 8);
    let next = cursor(&hits);
    assert_eq!(next["find"], "doc.*");
    let offset = next["offset"].as_u64().unwrap() as usize;
    assert!(source[offset..].to_lowercase().starts_with("doc.*"));
    let last = page(&tool, next).await.unwrap();
    assert!(last.model_view.contains(&format!("[@{offset} ## Rust]")));
    let args = json!({"url":URL,"find":" ","limit":1});
    assert!(page(&tool, args).await.is_err());
}
#[tokio::test]
async fn find_fits_complete_matches_and_resumes_at_the_first_omitted_hit() {
    let tool = Fetch::default();
    let text = format!(
        "needle one {}needle two {}needle three",
        "-".repeat(1200),
        "🦀".repeat(1200)
    );
    for cap in [640, 1100] {
        let first = fetch(
            &tool,
            json!({"url":URL,"find":"needle"}),
            "text/plain",
            text.clone(),
            cap,
        )
        .await
        .unwrap();
        assert!(first.truncated && first.model_view.len() <= cap);
        assert!(
            first.model_view.contains("needle one") && !first.model_view.contains("needle two")
        );
        let next = cursor(&first);
        assert_eq!(next["offset"], text.find("needle two").unwrap());
        assert!(
            page(&tool, next)
                .await
                .unwrap()
                .model_view
                .contains("needle two")
        );
    }
}

#[tokio::test]
async fn unsupported_documents_explain_that_no_conversion_ran() {
    for (mime, body, kind) in [
        (
            "application/zip",
            "PK\x03\x04invalid",
            "Unknown ZIP content",
        ),
        ("application/msword", "", "Office document"),
        ("text/plain", "data\0data", "Binary content"),
    ] {
        let err = fetch(
            &Fetch::default(),
            json!({"url":URL}),
            mime,
            body.into(),
            1024,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(&format!("{kind} detected. web_fetch supports HTML, Markdown, text, PDF and OOXML Office (.docx, .pptx, .xlsx). No document conversion was performed.")));
    }
}

#[tokio::test]
async fn html_provenance_and_warnings_survive_paging_and_find() {
    for (html, warning) in [
        (
            "<title>Just a moment...</title><main>Waiting for Cloudflare</main>",
            "access wall",
        ),
        (
            "<title>Site</title><main><h1>Access denied</h1>Details</main>",
            "access wall",
        ),
        (
            "<title>Site</title><main>Verify that you are human</main>",
            "access wall",
        ),
        (
            "<title>Site</title><article>Sign in to continue</article>",
            "access wall",
        ),
        (
            "<title>Site</title><p>Please enable JavaScript to continue.</p>",
            "JavaScript",
        ),
        (
            "<title>Site</title><p>First</p><p>Last</p>",
            "cleaned page body",
        ),
    ] {
        let tool = Fetch::default();
        let first = fetch(
            &tool,
            json!({"url":URL,"limit":2}),
            "text/html",
            html.into(),
            2048,
        )
        .await
        .unwrap();
        let mut args = cursor(&first);
        let second = page(&tool, args.clone()).await.unwrap();
        args["offset"] = json!(0);
        args["find"] = json!("i");
        let found = page(&tool, args).await.unwrap();
        assert!(found.model_view.contains("Matching passages"));
        let metadata = first
            .model_view
            .lines()
            .filter(|s| {
                [
                    "Title:",
                    "Fetched:",
                    "Bytes read:",
                    "Status:",
                    "Content type:",
                    "Warning:",
                ]
                .iter()
                .any(|key| s.starts_with(key))
            })
            .collect::<Vec<_>>();
        assert_eq!(metadata.len(), 6, "{}", first.model_view);
        for out in [&first, &second, &found] {
            assert!(metadata.iter().all(|line| out.model_view.contains(line)));
            assert!(out.model_view.contains(warning), "{}", out.model_view);
            let summary = out.evidence.preview().unwrap();
            assert!(
                summary.starts_with("200 OK · Markdown · 1 warning · "),
                "{summary}"
            );
            assert!(!summary.contains(warning));
        }
    }
}

#[tokio::test]
async fn title_is_bounded_and_a_javascript_mention_is_not_a_shell() {
    let body = format!(
        "<title>\x1b[1mAPI\x1b[0m\r\n {} </title><main hidden>NOISE</main>\
         <article>NOISE</article><main>Please enable JavaScript for search. {}</main>",
        "🦀".repeat(500),
        "Instructions. ".repeat(100)
    );
    let out = fetch(
        &Fetch::default(),
        json!({"url":URL}),
        "text/html",
        body,
        4096,
    )
    .await
    .unwrap();
    let title = out
        .model_view
        .lines()
        .find_map(|s| s.strip_prefix("Title: "))
        .unwrap();
    assert!(title.starts_with("API 🦀") && title.len() <= 500);
    assert!(!out.model_view.contains("NOISE") && !out.model_view.contains("Warning:"));
    assert!(!out.evidence.preview().unwrap().contains("API"));
}

#[tokio::test]
async fn readable_html_selects_cleaned_content_and_markdown_resolves_images() {
    let body = r#"<title>API &amp; SDK</title><base href="/v2/"><nav>NOISE</nav>
        <main><h1>Start</h1><script>NOISE</script><span hidden>NOISE</span>
        <img alt="Guide" src="intro.png"><a href="go#usage">Read</a></main><aside>NOISE</aside>"#;
    for (format, expected) in [
        ("html", "<h1>Start</h1>"),
        ("markdown", "![Guide](https://example.org/v2/intro.png)"),
    ] {
        let out = fetch(
            &Fetch::default(),
            json!({"url":URL,"format":format}),
            "text/html",
            body.into(),
            4096,
        )
        .await
        .unwrap();
        let view = out.model_view;
        assert!(
            view.contains("Title: API & SDK") && view.contains(expected),
            "{view}"
        );
        assert!(!view.contains("NOISE"));
        assert!(view.contains("https://example.org/v2/go#usage"));
        assert!(view.contains("https://example.org/v2/intro.png"));
    }
    let fragment = "<p>First</p><style>NOISE</style><template>NOISE</template><p>Last</p><footer>NOISE</footer>";
    for format in ["text", "html", "markdown"] {
        let out = fetch(
            &Fetch::default(),
            json!({"url":URL,"format":format}),
            "text/html",
            fragment.into(),
            4096,
        )
        .await
        .unwrap();
        let view = out.model_view;
        assert!(
            view.contains("Extraction: html-body")
                && view.contains("First")
                && view.contains("Last")
                && !view.contains("NOISE"),
            "{view}"
        );
    }
}

#[tokio::test]
async fn pre_comments_never_label_sections_or_passages() {
    let tool = Fetch::default();
    let html = "<main><h1>Usage</h1><pre><code class='language-sh'># comment\n``&#x1b;[0m`\n# fake\nrun</code></pre><h2>Next</h2></main>";
    let first = fetch(
        &tool,
        json!({"url":URL,"limit":1}),
        "text/html",
        html.into(),
        4096,
    )
    .await
    .unwrap();
    assert!(first.model_view.contains("@0 # Usage") && first.model_view.contains("## Next"));
    assert!(!first.model_view.contains("comment") && !first.model_view.contains("fake"));
    let mut args = cursor(&first);
    args["offset"] = json!(0);
    args["limit"] = json!(500);
    args["find"] = json!("run");
    let hits = page(&tool, args).await.unwrap().model_view;
    assert!(hits.contains("[@0 # Usage]"), "{hits}");
    assert!(
        hits.contains("````sh\n# comment\n```\n# fake\nrun\n````"),
        "{hits}"
    );
}

#[tokio::test]
async fn sanitized_markdown_owns_all_utf8_offsets_even_when_text_requested() {
    let tool = Fetch::default();
    let raw = "\x1b[31m🦀\x1b[0m\r\n\x1b]0;noise\x07# Title\rhi\x00\tbye\x7f\u{85}";
    let clean = "🦀\n# Title\nhi\tbye";
    let first = fetch(
        &tool,
        json!({"url":URL,"format":"text","limit":2}),
        "text/markdown",
        raw.into(),
        4096,
    )
    .await
    .unwrap();
    assert!(
        first
            .model_view
            .contains("Format: Markdown · Extraction: markdown")
    );
    assert!(first.model_view.contains("@5 # Title"));
    assert!(first.model_view.contains(&format!(
        "Bytes read: {} · Total extracted bytes: {}",
        raw.len(),
        clean.len()
    )));
    let mut args = cursor(&first);
    assert_eq!(args["offset"], 5);
    args["limit"] = json!(100);
    let rest = page(&tool, args.clone()).await.unwrap();
    assert!(
        rest.model_view.ends_with(&clean[5..]),
        "{}",
        rest.model_view
    );
    args["find"] = json!("hi");
    args["limit"] = json!(2);
    let hits = page(&tool, args).await.unwrap();
    assert!(hits.model_view.ends_with("[@13 # Title]\nhi"));
}

#[tokio::test]
async fn textual_application_types_are_plain_extractions_not_binary_media() {
    for mime in [
        "application/problem+json",
        "application/atom+xml",
        "application/javascript",
        "text/javascript",
        "application/graphql",
        "image/svg+xml",
        "application/octet-stream",
    ] {
        let out = fetch(
            &Fetch::default(),
            json!({"url":URL}),
            mime,
            "source".into(),
            1024,
        )
        .await;
        if matches!(mime, "image/svg+xml" | "application/octet-stream") {
            assert!(out.is_err());
        } else {
            let view = out.unwrap().model_view;
            assert!(view.contains("Extraction: plain-text") && view.ends_with("source"));
        }
    }
}

#[tokio::test]
async fn cancellation_during_a_ready_download_prevents_snapshot_publication() {
    let context = ctx(1024);
    let result = Fetch::default()
        .run(
            serde_json::from_value(json!({"url":URL})).unwrap(),
            &context,
            async |_, _| {
                context.cancel.cancel();
                Ok(http::Response::builder()
                    .header("content-type", "text/plain")
                    .body("ready")
                    .unwrap()
                    .into())
            },
        )
        .await;
    assert!(matches!(result, Err(ToolError::Cancelled)));
}

#[tokio::test(start_paused = true)]
async fn deadlines_schema_and_readability() {
    let tools = ToolCatalog::new([WebTools::default().fetch()]).unwrap();
    tools
        .validate("web_fetch", &json!({"url":URL,"limit":2}))
        .unwrap();
    for bad in [
        json!({"url":URL,"limit":32001}),
        json!({"url":URL,"find":"x".repeat(257)}),
        json!({"url":URL,"size":"private-value"}),
    ] {
        assert!(
            !tools
                .validate("web_fetch", &bad)
                .unwrap_err()
                .to_string()
                .contains("private-value")
        );
    }
    let tool = Fetch::default();
    let start = Instant::now();
    let err = tool
        .run(
            serde_json::from_value(json!({"url":URL})).unwrap(),
            &ctx(1024),
            async |_, _| std::future::pending().await,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"));
    assert_eq!(start.elapsed(), Duration::from_secs(30));
    tokio::time::resume();
    let out = fetch(
        &tool,
        json!({"url":URL,"readable":false,"format":"text"}),
        "text/html",
        "<nav>Nav</nav><main>Body</main>".into(),
        2048,
    )
    .await
    .unwrap();
    assert!(out.model_view.contains("Nav"));
}
