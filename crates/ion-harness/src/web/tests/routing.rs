use super::super::search::{Request, Search, SendError};
use super::*;
use reqwest::Request as Http;
use std::cell::{Cell, RefCell};

mod failures;
mod native;

fn bind(ids: &[&str], available: bool) -> Search {
    let s = serde_json::from_value(json!({"providers":ids})).unwrap();
    Search::bind(&s, Default::default(), Default::default(), |_| {
        available.then(|| "mock-secret".into())
    })
}
fn response(code: u16, payload: Value) -> Response {
    http::Response::builder()
        .status(code)
        .body(payload.to_string())
        .unwrap()
        .into()
}
fn fire() -> Response {
    response(200, json!({"success":true,"data":{"web":[]}}))
}
fn payload(req: &Http) -> Value {
    serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap()
}
fn params(req: &Http) -> std::collections::HashMap<String, String> {
    req.url().query_pairs().into_owned().collect()
}
async fn script(
    s: &Search,
    input: Value,
    replies: Vec<Response>,
) -> (Vec<Http>, Result<ToolOutput, ToolError>) {
    let calls = RefCell::new(vec![]);
    let replies = RefCell::new(replies.into_iter());
    let out = s
        .run(input, &ctx(50000), async |_, req| {
            calls.borrow_mut().push(req);
            Ok(replies.borrow_mut().next().unwrap())
        })
        .await;
    (calls.into_inner(), out)
}
#[tokio::test(start_paused = true)]
async fn default_is_not_keyless_and_batch_schema_depends_on_configured_availability() {
    let web = WebTools::default();
    let err = web
        .search()
        .execute(json!({"query":"hello"}), ctx(1024))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unsupported active model"));
    for (ids, available, ok) in [
        (&["parallel/fast"][..], true, true),
        (&["parallel/fast"], false, false),
        (&["exa/lite"], true, false),
    ] {
        let tools = ToolCatalog::new([Arc::new(bind(ids, available)) as Arc<dyn Tool>]).unwrap();
        assert_eq!(
            tools
                .validate("web_search", &json!({"query":["one","two"]}))
                .is_ok(),
            ok
        );
    }
    for bad in [
        json!({"query":"  "}),
        json!({"query":["a"," a"]}),
        json!({"query":["a","b","c","d"]}),
        json!({"query":"a","domains":{"include":["A.org"],"exclude":["a.org"]}}),
        json!({"query":"a","domains":{"exclude":["bad..org"]}}),
        json!({"query":"a","date_range":{"from":"2025-02-29"}}),
        json!({"query":"a","date_range":{"from":"2025-01-01T12:30"}}),
        json!({"query":"a","date_range":{"from":"2025-01-02","to":"2025-01-01"}}),
    ] {
        assert!(Request::parse(bad.clone()).is_err(), "{bad}")
    }
    let (calls, out) = script(
        &bind(&["native", "brave", "firecrawl"], false),
        json!({"query":"a","domains":{"include":[" EXAMPLE.org "]}}),
        vec![fire()],
    )
    .await;
    let first = &calls[0];
    assert_eq!(first.url().as_str(), "https://api.firecrawl.dev/v2/search");
    assert!(!first.headers().contains_key("authorization"));
    assert!(!first.headers().contains_key("cookie"));
    assert_eq!(
        payload(first),
        json!({"query":"a","limit":8,"sources":[{"type":"web"}],"includeDomains":["example.org"]})
    );
    assert!(
        out.unwrap()
            .evidence
            .preview()
            .unwrap()
            .starts_with("No results")
    );
}
#[test]
fn batch_limit_counts_query_characters_not_display_separators() {
    let query = |n| json!({"query":["猫".repeat(n), "a", "b"]});
    assert!(Request::parse(query(1998)).is_ok());
    assert!(Request::parse(query(1999)).is_err());
}

#[tokio::test(start_paused = true)]
async fn parallel_is_one_request_with_exact_product_and_policy() {
    for product in ["turbo", "fast", "basic", "advanced"] {
        let s = bind(
            &["firecrawl", &format!("parallel/{product}"), "exa/auto"],
            true,
        );
        let input = json!({
            "query":[" a ","b"], "objective":"find docs", "mode":"keyword", "max_results":16,
            "domains":{"include":["docs.org"],"exclude":["old.org"]},
            "date_range":{"from":"2024-02-29"}
        });
        let reply = json!({
            "results":[{"url":"https://docs.org/a","excerpts":["one","two"]}],
            "search_id":"abc"
        });
        let (calls, out) = script(&s, input, vec![response(200, reply)]).await;
        assert_eq!(calls.len(), 1);
        let req = &calls[0];
        assert_eq!(req.url().as_str(), "https://api.parallel.ai/v1/search");
        assert_eq!(req.headers()["x-api-key"], "mock-secret");
        assert_eq!(
            payload(req),
            json!({
                "mode":product, "search_queries":["a","b"], "max_chars_total":24000,
                "objective":"find docs\nPrefer sources matching the exact query terms.",
                "advanced_settings":{"max_results":16,"source_policy":{
                    "include_domains":["docs.org"], "exclude_domains":["old.org"], "after_date":"2024-02-29"
                }}
            })
        );
        let out = out.unwrap();
        assert_eq!(
            out.evidence.preview().unwrap(),
            format!("1 result · parallel/{product} · 2 queries · 1 warning · 0ms")
        );
        let view = out.model_view;
        assert!(
            view.contains("Applied: max_results, mode, domains, date_range, batch, objective")
                && view.contains("Request ID: abc")
                && view.contains("one two")
                && !view.contains("mock-secret")
        );
    }
}
#[tokio::test(start_paused = true)]
async fn summaries_only_count_warnings_and_report_provider_costs() {
    let search = bind(&["exa/lite"], true);
    let url = format!(
        "https://docs.org/{}",
        "a".repeat(8192 - "https://docs.org/".len())
    );
    let mut reply = json!({
        "costDollars":{"total":0.007}, "usage":{"total_tokens":123},
        "results":[{"url":url, "title":"Warning: $777", "costUsd":777}, {"url":format!("{url}a")}]
    });
    let request = json!({"query":"Warning: 11 queries"});
    let (_, out) = script(&search, request.clone(), vec![response(200, reply.clone())]).await;
    let out = out.unwrap();
    assert!(out.model_view.contains(&format!("<{url}>")));
    assert_eq!(
        out.evidence.preview(),
        Some("1 result · exa/lite · $0.007 · 1 warning · 0ms")
    );
    reply["results"].as_array_mut().unwrap().pop();
    reply["costDollars"] = json!({"total":"$0.99"});
    let response = http::Response::builder()
        .header("x-ratelimit-remaining", "3")
        .body(reply.to_string())
        .unwrap()
        .into();
    let (_, out) = script(&search, request, vec![response]).await;
    let out = out.unwrap();
    assert!(out.model_view.contains("Usage: rate limits"));
    assert_eq!(out.evidence.preview(), Some("1 result · exa/lite · 0ms"));
}

#[tokio::test]
async fn redundant_objectives_are_omitted_without_losing_mode_hints() {
    for (id, query, objective) in [
        ("exa/auto", json!("rust"), " rust "),
        ("parallel/fast", json!(["rust", "docs"]), "docs"),
        ("parallel/basic", json!(["rust", "docs"]), "rust | docs"),
    ] {
        let s = bind(&[id], true);
        for mode in ["auto", "keyword"] {
            let (calls, out) = script(
                &s,
                json!({"query":query,"objective":objective,"mode":mode}),
                vec![response(200, json!({"results":[]}))],
            )
            .await;
            let body = payload(&calls[0]);
            if mode == "auto" {
                assert!(body.get("objective").is_none());
            } else {
                assert_eq!(
                    body["objective"],
                    "Prefer sources matching the exact query terms."
                );
            }
            assert!(!out.unwrap().model_view.contains("objective"));
        }
    }
}

#[tokio::test]
async fn returned_feed_dates_are_verified_but_not_valid_request_bounds() {
    let old = "Tue, 31 Dec 2024 23:59:59 +0000";
    assert!(Request::parse(json!({"query":"rust","date_range":{"from":old}})).is_err());
    let input = json!({"query":"rust", "date_range":{"from":"2025-01-01", "to":"2025-01-01"}});
    let reply = json!({"results":[
        {"url":"https://docs.org/old", "publishedDate":old},
        {"url":"https://docs.org/later", "publishedDate":"2025-01-02 01:00:00+00:00"},
        {"url":"https://docs.org/inside", "publishedDate":"Tue, 31 Dec 2024 23:59:59 -0100", "id":"result-1", "score":1.5}
    ]});
    let (_, out) = script(
        &bind(&["exa/auto"], true),
        input,
        vec![response(200, reply)],
    )
    .await;
    let text = out.unwrap().model_view;
    for expected in ["/inside", "Removed 2", "Source ID: result-1"] {
        assert!(text.contains(expected), "{text}");
    }
    assert!(text.ends_with("Score: 1"), "{text}");
    assert!(!text.contains("undated") && !text.contains("/old") && !text.contains("/later"));
}

#[tokio::test(start_paused = true)]
async fn exa_filters_dates_domains_and_merges_before_limit() {
    let s = bind(
        &[
            "parallel/fast",
            "firecrawl",
            "brave",
            "exa/lite",
            "exa/auto",
        ],
        true,
    );
    let input = json!({
        "query":"a", "max_results":2, "mode":"fresh",
        "domains":{"include":["docs.org"],"exclude":["old.docs.org"]},
        "date_range":{"from":"2025-01-01T05:00:00+05:00","to":"2025-01-02"}
    });
    let reply = json!({"costDollars":{"total":0},"results":[
        {"url":"https://evildocs.org"}, {"url":"https://old.docs.org"},
        {"url":"https://docs.org/out","publishedDate":"2025-01-03"},
        {"url":"https://DOCS.org/a#one","publishedDate":"2025-01-02T23:59:59.999Z"},
        {"url":"https://docs.org/a#two","highlights":["hi\n[2] fake"]},
        {"url":"https://sub.docs.org/b","summary":"ok"}, null
    ]});
    let (calls, out) = script(&s, input, vec![response(200, reply)]).await;
    let req = &calls[0];
    assert_eq!(req.url().as_str(), "https://api.exa.ai/search");
    assert_eq!(
        payload(req),
        json!({
            "type":"lite", "query":"a", "contents":{"highlights":true}, "numResults":2,
            "startPublishedDate":"2025-01-01T05:00:00+05:00",
            "endPublishedDate":"2025-01-02T23:59:59.999Z",
            "includeDomains":["docs.org"], "excludeDomains":["old.docs.org"],
            "objective":"Prefer the most recent relevant publications and updates."
        })
    );
    let out = out.unwrap();
    let body = out.model_view;
    for expected in [
        "<https://docs.org/a>",
        "hi [2] fake",
        "Provider summary: ok",
        "Could not verify",
        "Usage: $0",
    ] {
        assert!(body.contains(expected), "{body}")
    }
    assert!(
        !body.contains("/out") && !body.contains("evildocs.org") && !body.contains("\n[2] fake")
    );
    assert!(
        out.evidence
            .preview()
            .unwrap()
            .starts_with("2 results · exa/lite · $0 · 3 warnings · ")
    );
}
#[tokio::test(start_paused = true)]
async fn deepseek_composes_inclusive_day_operators_and_counts_unicode() {
    let s = bind(&["deepseek", "exa/auto"], true);
    let input = json!({
        "query":"a", "domains":{"include":["a.org","b.org"],"exclude":["c.org"]},
        "date_range":{"from":"2024-03-01T00:00Z","to":"2024-03-02"}
    });
    let reply = json!({"results":[{"url":"https://a.org","summary":"summary","date":"2024-03-01","rerank_score":1.5}]});
    let (calls, out) = script(&s, input, vec![response(200, reply)]).await;
    let view = out.unwrap().model_view;
    assert!(view.contains("Provider summary") && view.contains("Score: 0.5"));
    assert_eq!(calls[0].headers()["authorization"], "Bearer mock-secret");
    assert_eq!(
        payload(&calls[0]),
        json!({"query":"a site:a.org OR site:b.org -site:c.org after:2024-02-29 before:2024-03-03","count":8,"need_content":false})
    );
    for n in [128, 129] {
        let (calls, _) = script(
            &s,
            json!({"query":"猫".repeat(n)}),
            vec![response(200, json!({"results":[]}))],
        )
        .await;
        assert_eq!(
            calls[0].url().host_str(),
            Some(if n == 128 {
                "api.deepseek.com"
            } else {
                "api.exa.ai"
            })
        );
    }
}
#[tokio::test(start_paused = true)]
async fn deepseek_never_claims_a_ranking_mode_even_with_a_date_filter() {
    let s = bind(&["deepseek"], true);
    for mode in ["auto", "fresh", "keyword"] {
        let input = json!({"query":"rust", "mode":mode, "date_range":{"from":"2025-01-01"}});
        let (calls, out) = script(&s, input, vec![response(200, json!({"results":[]}))]).await;
        assert_eq!(payload(&calls[0])["query"], "rust after:2024-12-31");
        let view = out.unwrap().model_view;
        assert!(
            view.contains("Applied: max_results, date_range\n"),
            "{view}"
        );
        assert_eq!(
            view.contains("ranking mode not supported"),
            mode != "auto",
            "{view}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn recent_posts_are_explicit_not_a_general_fallback() {
    let s = bind(&["firecrawl", "x"], true);
    let input = json!({
        "query":"rust", "max_results":1,
        "x":{"include_handles":["@ABC","def"],"exclude_handles":["xyz"]}
    });
    let reply = json!({
        "data":[{"id":"99","author_id":"u","text":"Hello"},{"id":"100"}],
        "includes":{"users":[{"id":"u","username":"abc"}]}
    });
    let (calls, out) = script(&s, input, vec![response(200, reply)]).await;
    let req = &calls[0];
    assert_eq!(req.method(), "GET");
    assert_eq!(req.url().path(), "/2/tweets/search/recent");
    assert_eq!(req.headers()["authorization"], "Bearer mock-secret");
    let q = params(req);
    assert_eq!(q["query"], "rust (from:abc OR from:def) -from:xyz");
    assert_eq!(q["max_results"], "10");
    assert_eq!(q["post.fields"], "created_at,author_id,public_metrics");
    let view = out.unwrap().model_view;
    assert!(
        view.contains("https://x.com/i/web/status/99")
            && view.contains("@abc")
            && !view.contains("/100")
    );
    assert!(
        script(&bind(&["x"], true), json!({"query":"a"}), vec![])
            .await
            .1
            .is_err()
    );
}
#[tokio::test]
async fn x_accepts_absent_but_not_malformed_post_data() {
    let s = bind(&["x"], true);
    for (body, empty) in [
        (json!({}), true),
        (json!({"meta":{}}), true),
        (json!({"data":null}), false),
        (json!({"errors":[{}]}), false),
    ] {
        let (_, out) = script(
            &s,
            json!({"query":"rust", "x":{}}),
            vec![response(200, body)],
        )
        .await;
        if empty {
            assert!(out.unwrap().model_view.contains("Sources: none"));
        } else {
            assert!(out.is_err());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn fallback_requires_positive_evidence_of_safe_refusal() {
    for (code, data, advance) in [
        (401, json!({}), true),
        (402, json!({}), true),
        (403, json!({}), true),
        (429, json!({}), true),
        (429, json!({"usage":{}}), false),
        (403, json!({"details":{"totalTokens":0}}), false),
        (402, json!({"costDollars":{"total":0}}), false),
        (503, json!({}), false),
        (200, json!({"results":[]}), false),
        (200, json!({"results":[{}]}), false),
        (200, json!({}), false),
    ] {
        let (calls, result) = script(
            &bind(&["exa/lite", "firecrawl"], true),
            json!({"query":"test"}),
            vec![response(code, data), fire()],
        )
        .await;
        assert_eq!(calls.len(), 1 + usize::from(advance));
        if advance {
            assert!(
                result
                    .unwrap()
                    .model_view
                    .contains("Attempted: exa/lite → firecrawl")
            )
        }
    }
    let (calls, out) = script(
        &bind(&["brave", "exa/auto"], true),
        json!({"query":"test"}),
        vec![response(402, json!({}))],
    )
    .await;
    assert_eq!(calls.len(), 1);
    assert!(out.unwrap_err().to_string().contains("no safe fallback"));
    let (calls, out) = script(
        &bind(&["parallel/fast", "exa/auto", "firecrawl"], true),
        json!({"query":"x","date_range":{"to":"2025-03-01"}}),
        vec![response(402, json!({}))],
    )
    .await;
    assert_eq!(calls.len(), 1);
    assert!(out.unwrap_err().to_string().contains("402"));
    let (calls, out) = script(
        &bind(&["exa/lite", "brave"], true),
        json!({"query":"test"}),
        vec![
            http::Response::builder()
                .status(429)
                .body("not JSON secret")
                .unwrap()
                .into(),
        ],
    )
    .await;
    assert_eq!(calls.len(), 1);
    assert!(!out.unwrap_err().to_string().contains("secret"));
}
#[tokio::test(start_paused = true)]
async fn transport_failures_and_shared_deadline() {
    for (id, timeout, allowed) in [
        ("firecrawl", false, true),
        ("firecrawl", true, false),
        ("exa/auto", false, false),
    ] {
        let calls = Cell::new(0);
        let result = bind(&[id, "parallel/basic"], true)
            .run(json!({"query":"a"}), &ctx(1024), async |_, _| {
                calls.set(calls.get() + 1);
                if calls.get() > 1 {
                    Ok(response(200, json!({"results":[]})))
                } else if timeout {
                    Err(SendError::Timeout)
                } else {
                    Err(SendError::Network)
                }
            })
            .await;
        assert_eq!(result.is_ok(), allowed);
        assert_eq!(calls.get(), 1 + usize::from(allowed));
    }
    let start = Instant::now();
    let calls = Cell::new(0);
    let err = bind(&["firecrawl", "brave", "exa/lite"], true)
        .run(json!({"query":"a"}), &ctx(1024), async |_, _| {
            calls.set(calls.get() + 1);
            tokio::time::sleep(Duration::from_secs(40)).await;
            Ok(response(429, json!({})))
        })
        .await
        .unwrap_err();
    assert_eq!(calls.get(), 2);
    assert_eq!(start.elapsed(), Duration::from_secs(60));
    assert!(err.to_string().contains("timed out"));
    assert!(err.to_string().contains("earlier attempts: firecrawl"));
    let context = ctx(1024);
    let calls = Cell::new(0);
    let err = bind(&["firecrawl", "brave"], true)
        .run(json!({"query":"a"}), &context, async |_, _| {
            calls.set(calls.get() + 1);
            context.cancel.cancel();
            Ok(response(503, json!({})))
        })
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::Cancelled));
    assert_eq!(calls.get(), 1);
}
#[tokio::test(start_paused = true)]
async fn cooldowns_use_account_names_and_explicit_delays() {
    let settings = serde_json::from_value(json!({"providers":[
        "firecrawl", "parallel/basic", "parallel/fast",
        {"provider":"parallel/fast","credential":"PARALLEL_WORK_API_KEY"}
    ]}))
    .unwrap();
    let s = Search::bind(&settings, Default::default(), Default::default(), |name| {
        Some(format!("test-{name}"))
    });
    let first = http::Response::builder()
        .status(403)
        .header("retry-after-ms", "2000")
        .body("")
        .unwrap()
        .into();
    let second = http::Response::builder()
        .status(402)
        .header("retry-after", "8")
        .body("{}")
        .unwrap()
        .into();
    let (calls, output) = script(
        &s,
        json!({"query":"q"}),
        vec![first, second, response(200, json!({"results":[]}))],
    )
    .await;
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[2].headers()["x-api-key"],
        "test-PARALLEL_WORK_API_KEY"
    );
    assert!(!output.unwrap().model_view.contains("test-PARALLEL"));
    let (calls, _) = script(
        &s,
        json!({"query":"q"}),
        vec![response(200, json!({"results":[]}))],
    )
    .await;
    assert_eq!(
        calls[0].headers()["x-api-key"],
        "test-PARALLEL_WORK_API_KEY"
    );
    advance(Duration::from_secs(2)).await;
    let (calls, _) = script(&s, json!({"query":"q"}), vec![fire()]).await;
    assert_eq!(calls[0].url().host_str(), Some("api.firecrawl.dev"));
}

#[tokio::test(start_paused = true)]
async fn cooldowns_are_shared_by_credential_and_firecrawl_refusals_expire() {
    let s = bind(&["exa/lite", "exa/auto", "firecrawl"], true);
    let first = http::Response::builder()
        .status(429)
        .header("Retry-After", "10")
        .body("{}")
        .unwrap()
        .into();
    let (calls, out) = script(
        &s,
        json!({"query":"a"}),
        vec![first, response(402, json!({}))],
    )
    .await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].url().host_str(), Some("api.firecrawl.dev"));
    assert!(out.is_err());
    assert!(script(&s, json!({"query":"a"}), vec![]).await.1.is_err());
    advance(Duration::from_secs(10)).await;
    let (calls, _) = script(
        &s,
        json!({"query":"a"}),
        vec![response(401, json!({})), response(401, json!({}))],
    )
    .await;
    assert_eq!(calls.len(), 2);
    advance(Duration::from_secs(50)).await;
    assert!(
        script(
            &s,
            json!({"query":"a"}),
            vec![response(401, json!({})), response(401, json!({})), fire()]
        )
        .await
        .1
        .is_ok()
    );
}
#[tokio::test(start_paused = true)]
async fn brave_spaces_starts_and_honors_multiple_windows() {
    let s = bind(&["brave", "firecrawl"], true);
    let input = json!({"query":"rust","mode":"fresh","domains":{"include":["a.org","b.org"],"exclude":["c.org"]}});
    let start = Instant::now();
    let (calls, _) = script(
        &s,
        input.clone(),
        vec![response(200, json!({"web":{"results":[]}}))],
    )
    .await;
    let q = params(&calls[0]);
    assert_eq!(q["q"], "(site:a.org OR site:b.org) rust -site:c.org");
    assert!(!q.contains_key("freshness"));
    assert_eq!(calls[0].headers()["x-subscription-token"], "mock-secret");
    let reply = http::Response::builder()
        .header("x-ratelimit-remaining", "0, 0")
        .header("x-ratelimit-limit", "0, 200")
        .header("x-ratelimit-reset", "999, 30")
        .body(r#"{"web":{"results":[]}}"#)
        .unwrap()
        .into();
    let result = script(&s, input.clone(), vec![reply]).await.1.unwrap();
    assert!(result.model_view.contains("0/200"));
    assert!(result.model_view.contains("ranking mode not supported"));
    assert!(
        result
            .model_view
            .contains("Applied: max_results, domains\n")
    );
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    assert_eq!(
        script(&s, json!({"query":"a"}), vec![fire()]).await.0[0]
            .url()
            .host_str(),
        Some("api.firecrawl.dev")
    );
    advance(Duration::from_secs(30)).await;
    assert_eq!(
        script(&s, input, vec![response(402, json!({}))]).await.0[0]
            .url()
            .host_str(),
        Some("api.search.brave.com")
    );
}
#[tokio::test]
async fn urls_come_before_excerpts_and_summaries_are_bounded_and_trusted() {
    let s = bind(&["firecrawl"], true);
    for cap in [0, 10, 150, 60000] {
        let hits = (0..20)
            .map(|i| {
                json!({
                    "url":format!("https://example.org/{i}"), "description":"猫".repeat(1200)
                })
            })
            .collect::<Vec<_>>();
        let reply = json!({"success":true,"data":{"web":hits}});
        let out = s
            .run(
                json!({"query":"q","max_results":20}),
                &ctx(cap),
                async |_, _| Ok(response(200, reply.clone())),
            )
            .await
            .unwrap();
        assert!(out.truncated && out.model_view.len() <= cap.min(45000));
        assert!(out.evidence.preview().unwrap().contains("truncated"));
        if cap >= 150 {
            assert!(out.model_view.contains("<https://example.org/1>"))
        }
        if cap > 45000 {
            assert_eq!(out.model_view.matches("https://example.org").count(), 20);
            assert!(!out.model_view.contains(&"猫".repeat(1001)))
        }
    }
}
