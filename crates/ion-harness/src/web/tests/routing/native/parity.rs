use super::*;

#[tokio::test]
async fn failed_responses_keep_usage_and_ids_without_publishing_provisional_items() {
    let f = Fixture::new().await;
    let s = f.search(&route("openai"), &["native", "firecrawl"]);
    let mut root = json!({"id":"resp-123", "status":"failed", "usage":{"input_tokens":10,"output_tokens":20,"total_tokens":30},"error":"private"});
    let mut replies = vec![response(200, root.clone())];
    for event in ["response.incomplete", "response.failed", "error"] {
        replies.push(sse(&[json!({"type":"response.output_item.done","item":{"type":"web_search_call","sources":[{"url":"https://private.org"}]}}), json!({"type":event,"response":root})]));
    }
    root.as_object_mut().unwrap().remove("error");
    root["status"] = json!("completed");
    root["output"] = json!([{"type":"web_search_call","status":"failed"}]);
    replies.push(response(200, root.clone()));
    replies.push(sse(&[json!({"type":"response.completed","response":root})]));
    replies.push(sse(&[
        json!({"type":"response.output_item.done","item":null}),
        json!({"type":"response.completed","response":root}),
    ]));
    for reply in replies {
        let (calls, out) = script(&s, json!({"query":"q"}), vec![reply]).await;
        assert_eq!(calls.len(), 1);
        let message = out.unwrap_err().to_string();
        for expected in [
            "resp-123",
            "input_tokens=10",
            "output_tokens=20",
            "total_tokens=30",
            "HTTP 200",
        ] {
            assert!(message.contains(expected), "{message}");
        }
        assert!(!message.contains("private"));
    }
}

#[tokio::test]
async fn native_errors_preserve_reported_usage_and_only_safe_tool_codes() {
    let f = Fixture::new().await;
    for (provider, body, expected) in [
        (
            "anthropic",
            json!({"id":"msg-1", "usage":{"input_tokens":12,"server_tool_use":{"web_search_requests":2}}, "content":[{"type":"web_search_tool_result","content":{"type":"web_search_tool_result_error","error_code":"too_many_requests","message":"private"}}]}),
            vec![
                "msg-1",
                "too_many_requests",
                "input_tokens=12",
                "web_search_requests=2",
            ],
        ),
        (
            "anthropic",
            json!({"usage":{"output_tokens":5}, "content":[{"type":"web_search_tool_result","content":[{"error_code":"private"}]}]}),
            vec!["unknown", "output_tokens=5"],
        ),
        (
            "google",
            json!({"responseId":"g-1", "usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":3,"totalTokenCount":13},"candidates":[{"groundingMetadata":{"webSearchQueries":["private"]}}]}),
            vec![
                "g-1",
                "promptTokenCount=8",
                "candidatesTokenCount=3",
                "totalTokenCount=13",
                "grounding queries=1",
            ],
        ),
    ] {
        let s = f.search(&route(provider), &["native", "firecrawl"]);
        let (calls, out) = script(&s, json!({"query":"q"}), vec![response(200, body)]).await;
        assert_eq!(calls.len(), 1);
        let message = out.unwrap_err().to_string();
        for expected in expected {
            assert!(message.contains(expected), "{message}");
        }
        assert!(!message.contains("private"));
    }
}

#[tokio::test]
async fn blank_excerpts_do_not_upgrade_provider_text_or_prevent_merging() {
    let f = Fixture::new().await;
    let url = "https://docs.org/a";
    for (provider, reply) in [
        (
            "openai",
            json!({"status":"completed","output":[{"type":"web_search_call","results":[{"url":url,"snippet":"  ","text":"fallback"}]}]}),
        ),
        (
            "anthropic",
            json!({"content":[{"type":"web_search_tool_result","content":[{"url":url,"text":"fallback"},{"error_code":"unavailable"}]},{"type":"text","citations":[{"type":"web_search_result_location","url":url,"cited_text":"  \n"}]}]}),
        ),
    ] {
        let s = f.search(&route(provider), &["native"]);
        let (_, out) = script(&s, json!({"query":"q"}), vec![response(200, reply)]).await;
        let text = out.unwrap().model_view;
        assert!(
            text.contains("Provider text: fallback") && !text.contains("Provider excerpt"),
            "{text}"
        );
        if provider == "anthropic" {
            assert!(text.contains("tool error: unavailable"));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn gemini_probes_four_at_a_time_and_preserves_order_and_provenance() {
    let f = Fixture::new().await;
    let s = f.search(&route("google"), &["native"]);
    let base = "https://vertexaisearch.cloud.google.com/grounding-api-redirect/";
    let chunks = (0..12)
        .map(|i| json!({"web":{"uri":format!("{base}{i}")}}))
        .collect::<Vec<_>>();
    let active = Cell::new(0);
    let peak = Cell::new(0);
    let count = Cell::new(0);
    let out = s
        .run(json!({"query":"q"}), &ctx(50000), async |_, req| {
            if req.method() == reqwest::Method::POST {
                return Ok(response(
                    200,
                    json!({"candidates":[{"groundingMetadata":{"groundingChunks":chunks}}]}),
                ));
            }
            assert_eq!(req.method(), reqwest::Method::HEAD);
            assert!(req.headers().is_empty());
            count.set(count.get() + 1);
            active.set(active.get() + 1);
            peak.set(peak.get().max(active.get()));
            let id = req
                .url()
                .as_str()
                .strip_prefix(base)
                .unwrap()
                .parse::<u64>()
                .unwrap();
            tokio::time::sleep(Duration::from_millis(1000 - id * 20)).await;
            active.set(active.get() - 1);
            Ok(http::Response::builder()
                .status(302)
                .header("location", format!("https://docs.org/{id}"))
                .body("")
                .unwrap()
                .into())
        })
        .await
        .unwrap();
    assert_eq!((count.get(), peak.get()), (8, 4));
    for i in 0..8 {
        assert!(out.model_view.contains(&format!(
            "[{}] <https://docs.org/{i}> · Grounding: <{base}{i}>",
            i + 1
        )));
    }
}

#[tokio::test]
async fn deepseek_cannot_fall_back_to_a_saved_key_when_its_bound_source_disappears() {
    let f = Fixture::new().await;
    let name = "DEEPSEEK_ION_TEST_API_KEY";
    let mut active = route("deepseek");
    let mut ep = f.home.resolve_endpoint(&active).unwrap();
    active.api_key_env = Some(name.into());
    let saved = SearchTarget::bound(&active, &ep, None, None).unwrap();
    ep.api_key = Some("direct-secret".into());
    let target = SearchTarget::bound(&active, &ep, Some(name), None).unwrap();
    assert_ne!(saved.identity(), target.identity());
    let models = SearchModels::new(&f.home, &f.config, Some(target));
    let settings = serde_json::from_value(
        json!({"providers":[{"provider":"deepseek","credential":name},"native"]}),
    )
    .unwrap();
    let both = Search::bind(&settings, Default::default(), models.clone(), |_| {
        Some("direct-secret".into())
    });
    let (calls, out) = script(&both, json!({"query":"q"}), vec![response(401, json!({}))]).await;
    assert_eq!(calls.len(), 1);
    // Deduplicate by source before a second credential lookup.
    assert!(!out.unwrap_err().to_string().contains("skipped"));
    let s = Search::new(&SearchSettings::default(), Default::default(), models);
    let (calls, out) = script(&s, json!({"query":"q"}), vec![]).await;
    assert!(calls.is_empty());
    assert!(
        out.unwrap_err()
            .to_string()
            .contains("credential source changed")
    );
}

#[tokio::test(start_paused = true)]
async fn native_and_direct_deepseek_have_separate_account_cooldowns() {
    let f = Fixture::new().await;
    let settings = serde_json::from_value(json!({"providers":["native","deepseek"]})).unwrap();
    let s = Search::bind(
        &settings,
        Default::default(),
        f.models(&route("deepseek")),
        |name| {
            assert_eq!(name, "DEEPSEEK_API_KEY");
            Some("direct-secret".into())
        },
    );
    let input = json!({"query":"q"});
    let refusal = http::Response::builder()
        .status(429)
        .header("retry-after", "30")
        .body("{}")
        .unwrap()
        .into();
    let ok = || response(200, json!({"results":[]}));
    let (calls, out) = script(&s, input.clone(), vec![refusal, ok()]).await;
    assert!(out.is_ok() && calls.len() == 2);
    assert_eq!(
        calls[0].headers()["authorization"],
        "Bearer sk-deepseek-secret"
    );
    assert_eq!(calls[1].headers()["authorization"], "Bearer direct-secret");
    assert!(calls[1].headers()["authorization"].is_sensitive());
    assert_eq!(calls[0].url(), calls[1].url());
    let (calls, _) = script(&s, input.clone(), vec![ok()]).await;
    assert_eq!(calls[0].headers()["authorization"], "Bearer direct-secret");
    advance(Duration::from_secs(30)).await;
    let (calls, _) = script(&s, input, vec![ok()]).await;
    assert_eq!(
        calls[0].headers()["authorization"],
        "Bearer sk-deepseek-secret"
    );
}
