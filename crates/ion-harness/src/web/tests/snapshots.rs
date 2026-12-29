use super::super::fetch::{Fetch, Request};
use super::*;
const URL: &str = "https://example.org/start";
fn cursor(output: &ToolOutput) -> Value {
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
async fn page(tool: &Fetch, input: Value) -> Result<ToolOutput, ToolError> {
    tool.run(
        serde_json::from_value(input).unwrap(),
        &ctx(48000),
        async |_, _| panic!("snapshot must never refetch"),
    )
    .await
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
    assert!(out.evidence.preview().unwrap().contains("more available"));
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
#[tokio::test(start_paused = true)]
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
