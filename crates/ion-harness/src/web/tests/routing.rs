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

#[test]
fn schema_and_authority_follow_eligible_bindings_not_configured_products_or_secrets() {
    assert!(WebTools::default().search().is_none());
    let settings = serde_json::from_value(json!({"providers":["native", "parallel/fast", {"provider":"exa/lite","credential":"EXA_WORK_API_KEY"}, "firecrawl"]})).unwrap();
    let mut identities = std::collections::HashSet::new();
    for (parallel, exa) in [(false, false), (true, false), (false, true), (true, true)] {
        let build = |key: &str| {
            Search::bind(
                &settings,
                Default::default(),
                Default::default(),
                |name| match name {
                    "PARALLEL_API_KEY" if parallel => Some(key.into()),
                    "EXA_WORK_API_KEY" if exa => Some(key.into()),
                    _ => None,
                },
            )
        };
        let s = build("mock-secret");
        let id = s.execution_identity();
        assert_eq!(id, build("rotated").execution_identity());
        assert!(!id.contains("mock-secret") && identities.insert(id));
        let tools = ToolCatalog::new([Arc::new(s) as Arc<dyn Tool>]).unwrap();
        for (field, value, allowed) in [
            ("query", json!(["one", "two"]), parallel),
            ("objective", json!("docs"), parallel || exa),
            ("date_range", json!({"from":"2025-01-01"}), parallel || exa),
            ("date_range", json!({"to":"2025-01-01"}), exa),
            ("mode", json!("fresh"), false),
            ("x", json!({}), false),
        ] {
            let mut input = json!({"query":"rust"});
            input[field] = value;
            assert_eq!(
                tools.validate("web_search", &input).is_ok(),
                allowed,
                "{input}"
            );
        }
    }
    assert!(!bind(&["native", "parallel/fast", "exa/lite"], false).eligible());
}

#[test]
fn selection_and_launch_policy_do_not_depend_on_eligibility() {
    let fire = bind(&["firecrawl"], false);
    let native = bind(&["native"], false);
    let disabled = ToolSelection {
        defaults: Some("-web_search"),
        ..Default::default()
    };
    assert_eq!(native.status(Default::default()).state, "Unavailable");
    assert_eq!(fire.status(Default::default()).state, "On · Firecrawl");
    for s in [&fire, &native] {
        assert_eq!(s.status(disabled).state, "Off");
        let locked = s.status(ToolSelection {
            exclude_tools: Some("web_search"),
            ..Default::default()
        });
        assert_eq!(locked.state, "Locked");
        assert!(!locked.installed);
    }
    let peer = WebTools::new(
        &serde_json::from_value(json!({"providers":["firecrawl"]})).unwrap(),
        SearchModels::Peer,
    );
    assert_eq!(peer.status(Default::default()).state, "Managed by ACP peer");
    assert!(peer.search().is_none());
}

#[test]
fn validate_filters_and_count_query_characters_not_display_separators() {
    assert!(Request::parse(json!({"query":["猫".repeat(1998),"a","b"]})).is_ok());
    for bad in [
        json!({"query":"  "}),
        json!({"query":["a"," a"]}),
        json!({"query":["a","b","c","d"]}),
        json!({"query":["猫".repeat(1999),"a","b"]}),
        json!({"query":"a","x":{}}),
        json!({"query":"a","mode":"fresh"}),
        json!({"query":"a","domains":{"include":["A.org"],"exclude":["a.org"]}}),
        json!({"query":"a","domains":{"exclude":["bad..org"]}}),
        json!({"query":"a","date_range":{"from":"2025-02-29"}}),
        json!({"query":"a","date_range":{"from":"2025-01-01T12:30"}}),
        json!({"query":"a","date_range":{"from":"2025-01-02","to":"2025-01-01"}}),
    ] {
        assert!(Request::parse(bad.clone()).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn missing_keys_skip_to_explicit_keyless_route() {
    let (calls, out) = script(
        &bind(&["native", "parallel/fast", "firecrawl"], false),
        json!({"query":"a","domains":{"include":[" EXAMPLE.org "]}}),
        vec![fire()],
    )
    .await;
    let first = &calls[0];
    assert_eq!(first.url().as_str(), "https://api.firecrawl.dev/v2/search");
    for name in ["authorization", "cookie", "x-api-key"] {
        assert!(!first.headers().contains_key(name));
    }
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

#[tokio::test(start_paused = true)]
async fn parallel_is_one_request_with_exact_product_and_policy() {
    let s = bind(&["firecrawl", "parallel/fast", "exa/lite"], true);
    let input = json!({"query":[" a ","b"], "objective":"find docs", "max_results":16,
        "domains":{"include":["docs.org"],"exclude":["old.org"]},"date_range":{"from":"2024-02-29"}});
    let reply = json!({"results":[{"url":"https://docs.org/a","excerpts":["one","two"],"publish_date":"2024-03-01"},{"url":"https://docs.org/b"}],"search_id":"abc"});
    let (calls, out) = script(&s, input, vec![response(200, reply)]).await;
    assert_eq!(calls.len(), 1);
    let req = &calls[0];
    assert_eq!(req.url().as_str(), "https://api.parallel.ai/v1/search");
    assert_eq!(req.headers()["x-api-key"], "mock-secret");
    assert_eq!(
        payload(req),
        json!({"mode":"fast", "search_queries":["a","b"], "max_chars_total":24000,"objective":"find docs",
        "advanced_settings":{"max_results":16,"source_policy":{"include_domains":["docs.org"], "exclude_domains":["old.org"], "after_date":"2024-02-29"}}})
    );
    let out = out.unwrap();
    assert_eq!(
        out.evidence.preview().unwrap(),
        "1 result · parallel/fast · 2 queries · 1 warning · 0ms"
    );
    let view = out.model_view;
    assert!(
        view.contains("Applied: max_results, domains, date_range, batch, objective")
            && view.contains("Request ID: abc")
            && view.contains("one two")
            && view.contains("Excluded 1")
            && !view.contains("/b>")
            && !view.contains("mock-secret")
    );
}

#[tokio::test]
async fn every_tier_selects_its_wire_product_and_advertises_only_its_filters() {
    for id in [
        "parallel/turbo",
        "parallel/fast",
        "parallel/basic",
        "parallel/advanced",
        "exa/lite",
        "exa/auto",
    ] {
        let (family, tier) = id.split_once('/').unwrap();
        let parallel = family == "parallel";
        let search = bind(&[id], true);
        let reference = bind(
            &[if parallel {
                "parallel/fast"
            } else {
                "exa/lite"
            }],
            true,
        );
        assert_eq!(search.spec(), reference.spec());
        let mut input = json!({"query":"rust", "objective":"official docs"});
        if parallel {
            input["query"] = json!(["rust", "cargo"]);
        } else {
            input["date_range"] = json!({"to":"2025-01-31"});
        }
        let (calls, out) = script(&search, input, vec![response(200, json!({"results":[]}))]).await;
        let body = payload(&calls[0]);
        assert_eq!(body[if parallel { "mode" } else { "type" }], tier);
        assert_eq!(body["objective"], "official docs");
        let view = out.unwrap().model_view;
        assert!(
            view.contains(&format!("Provider: {id}")) && view.contains(", objective\n"),
            "{view}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn tier_cooldowns_follow_the_credential_not_the_product() {
    let s = bind(&["exa/lite", "exa/auto", "firecrawl"], true);
    let input = json!({"query":"test"});
    let refusal = http::Response::builder()
        .status(429)
        .header("retry-after", "10")
        .body("{}")
        .unwrap()
        .into();
    let (calls, out) = script(&s, input.clone(), vec![refusal, fire()]).await;
    assert!(out.is_ok());
    assert_eq!(calls[1].url().host_str(), Some("api.firecrawl.dev"));
    advance(Duration::from_secs(10)).await;
    let (calls, out) = script(
        &s,
        input,
        vec![
            response(401, json!({})),
            response(200, json!({"results":[]})),
        ],
    )
    .await;
    assert!(out.is_ok());
    assert_eq!(payload(&calls[1])["type"], "auto");
}

#[tokio::test(start_paused = true)]
async fn brave_paces_starts_filters_domains_and_honors_all_quota_windows() {
    let settings = serde_json::from_value(
        json!({"providers":[{"provider":"brave","credential":"BRAVE_WORK_API_KEY"},"firecrawl"]}),
    )
    .unwrap();
    let s = Search::bind(&settings, Default::default(), Default::default(), |name| {
        assert_eq!(name, "BRAVE_WORK_API_KEY");
        Some("brave-secret".into())
    });
    let input = json!({"query":"rust", "max_results":4,"domains":{"include":["a.org","b.org"],"exclude":["old.a.org"]}});
    let start = Instant::now();
    let (calls, out) = script(&s, input.clone(), vec![response(200, json!({"web":{"results":[
        {"url":"https://a.org","description":"found"}, {"url":"https://old.a.org"}, {"url":"https://c.org"}
    ]}}))]).await;
    let req = &calls[0];
    assert_eq!(req.method(), reqwest::Method::GET);
    assert_eq!(req.url().host_str(), Some("api.search.brave.com"));
    let params: std::collections::HashMap<_, _> = req.url().query_pairs().collect();
    assert_eq!(
        params["q"],
        "(site:a.org OR site:b.org) rust -site:old.a.org"
    );
    assert_eq!(params["count"], "4");
    assert_eq!(params.len(), 2);
    assert_eq!(req.headers()["x-subscription-token"], "brave-secret");
    assert!(req.headers()["x-subscription-token"].is_sensitive());
    let view = out.unwrap().model_view;
    assert!(view.contains("found") && view.contains("Removed 2 results"));
    let reply = http::Response::builder()
        .header("x-brave-request-id", "brave-123")
        .header("x-ratelimit-remaining", "0, 0, 0")
        .header("x-ratelimit-limit", "0, 200, 1")
        .header("x-ratelimit-reset", "999, 30, 1")
        .body(r#"{"web":{"results":[]}}"#)
        .unwrap()
        .into();
    let view = script(&s, input.clone(), vec![reply])
        .await
        .1
        .unwrap()
        .model_view;
    assert!(view.contains("0/200") && view.contains("brave-123") && view.contains("retry in 30s"));
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    advance(Duration::from_secs(29)).await;
    let (calls, _) = script(&s, json!({"query":"test"}), vec![fire()]).await;
    assert_eq!(calls[0].url().host_str(), Some("api.firecrawl.dev"));
    advance(Duration::from_secs(1)).await;
    let (calls, _) = script(
        &s,
        input,
        vec![response(200, json!({"web":{"results":[]}}))],
    )
    .await;
    assert_eq!(calls[0].url().host_str(), Some("api.search.brave.com"));
}

#[tokio::test(start_paused = true)]
async fn summaries_only_count_warnings_and_report_provider_costs() {
    let search = bind(&["exa/lite"], true);
    let url = format!(
        "https://docs.org/{}",
        "a".repeat(8192 - "https://docs.org/".len())
    );
    let mut reply = json!({"costDollars":{"total":0.007}, "usage":{"total_tokens":123},
        "results":[{"url":url, "title":"Warning: $777", "costUsd":777}, {"url":format!("{url}a")}]});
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
async fn redundant_objectives_are_omitted() {
    for (id, query, objective) in [
        ("exa/lite", json!("rust"), " rust "),
        ("parallel/fast", json!(["rust", "docs"]), "docs"),
        ("parallel/fast", json!(["rust", "docs"]), "rust | docs"),
    ] {
        let (calls, out) = script(
            &bind(&[id], true),
            json!({"query":query,"objective":objective}),
            vec![response(200, json!({"results":[]}))],
        )
        .await;
        assert!(payload(&calls[0]).get("objective").is_none());
        assert!(!out.unwrap().model_view.contains("objective"));
    }
}

#[tokio::test]
async fn exa_filters_dates_domains_and_merges_before_limit() {
    let s = bind(&["parallel/fast", "firecrawl", "exa/lite"], true);
    let old = "Tue, 31 Dec 2024 23:59:59 +0000";
    assert!(Request::parse(json!({"query":"rust","date_range":{"from":old}})).is_err());
    let input = json!({"query":"a", "max_results":2,"objective":"rust",
        "domains":{"include":["docs.org"],"exclude":["old.docs.org"]},
        "date_range":{"from":"2025-01-01T05:00:00+05:00","to":"2025-01-02"}});
    let reply = json!({"costDollars":{"total":0},"results":[
        {"url":"https://evildocs.org"}, {"url":"https://old.docs.org"},
        {"url":"https://docs.org/out","publishedDate":old},
        {"url":"https://docs.org/late","publishedDate":"2025-01-03"},
        {"url":"https://docs.org/unknown","publishedDate":"??"}, {"url":"https://docs.org/undated"},
        {"url":"https://DOCS.org/a#one","publishedDate":"2025-01-02T23:59:59.999Z"},
        {"url":"https://docs.org/a#two","publishedDate":"2025-01-02","highlights":["hi\n[2] fake"]},
        {"url":"https://sub.docs.org/b","summary":"ok","publishedDate":"Tue, 31 Dec 2024 23:59:59 -0100","id":"result-1","score":1.5}, null]});
    let (calls, out) = script(&s, input, vec![response(200, reply)]).await;
    let req = &calls[0];
    assert_eq!(req.url().as_str(), "https://api.exa.ai/search");
    assert_eq!(
        payload(req),
        json!({"type":"lite", "query":"a", "contents":{"highlights":true}, "numResults":2,
        "startPublishedDate":"2025-01-01T05:00:00+05:00","endPublishedDate":"2025-01-02T23:59:59.999Z",
        "includeDomains":["docs.org"], "excludeDomains":["old.docs.org"],"objective":"rust"})
    );
    let out = out.unwrap();
    let body = out.model_view;
    for expected in [
        "<https://docs.org/a>",
        "hi [2] fake",
        "Provider summary: ok",
        "Excluded 2",
        "Removed 4",
        "Usage: $0",
        "Source ID: result-1",
        "Score: 1",
    ] {
        assert!(body.contains(expected), "{body}")
    }
    for bad in [
        "/unknown",
        "/undated",
        "/out",
        "/late",
        "evildocs.org",
        "\n[2] fake",
    ] {
        assert!(!body.contains(bad));
    }
    assert!(
        out.evidence
            .preview()
            .unwrap()
            .starts_with("2 results · exa/lite · $0 · 3 warnings · ")
    );
}

#[tokio::test(start_paused = true)]
async fn fallback_requires_positive_evidence_of_safe_refusal() {
    let (calls, out) = script(
        &bind(&["brave", "exa/auto"], true),
        json!({"query":"test"}),
        vec![response(402, json!({}))],
    )
    .await;
    assert_eq!(calls.len(), 1);
    assert!(out.unwrap_err().to_string().contains("no safe fallback"));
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
        &bind(&["parallel/fast", "exa/lite", "firecrawl"], true),
        json!({"query":"x","date_range":{"to":"2025-03-01"}}),
        vec![response(402, json!({}))],
    )
    .await;
    assert_eq!(calls.len(), 1);
    assert!(out.unwrap_err().to_string().contains("402"));
}
#[tokio::test(start_paused = true)]
async fn transport_failures_and_shared_deadline() {
    for (id, timeout, allowed) in [
        ("firecrawl", false, true),
        ("firecrawl", true, false),
        ("exa/lite", false, false),
    ] {
        let calls = Cell::new(0);
        let result = bind(&[id, "parallel/fast"], true)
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
    let err = bind(&["firecrawl", "parallel/fast", "exa/lite"], true)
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
    let err = bind(&["firecrawl", "exa/lite"], true)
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
async fn cooldowns_follow_the_accepted_credential_but_do_not_change_authority() {
    let limits = Arc::default();
    let build = |route: Value| {
        Search::bind(
            &serde_json::from_value(json!({"providers":[route]})).unwrap(),
            Arc::clone(&limits),
            Default::default(),
            |name| Some(format!("test-{name}")),
        )
    };
    let s = build(json!("parallel/fast"));
    let before = s.execution_identity();
    let first = http::Response::builder()
        .status(429)
        .header("retry-after-ms", "2000")
        .body("{}")
        .unwrap()
        .into();
    let input = json!({"query":"q"});
    let _ = script(&s, input.clone(), vec![first]).await;
    assert_eq!(s.execution_identity(), before);
    assert!(script(&s, input.clone(), vec![]).await.1.is_err());
    let work = build(json!({"provider":"parallel/fast","credential":"PARALLEL_WORK_API_KEY"}));
    let success = || response(200, json!({"results":[]}));
    let (calls, output) = script(&work, input.clone(), vec![success()]).await;
    assert_eq!(
        calls[0].headers()["x-api-key"],
        "test-PARALLEL_WORK_API_KEY"
    );
    assert!(!output.unwrap().model_view.contains("test-PARALLEL"));
    advance(Duration::from_secs(2)).await;
    assert!(script(&s, input, vec![success()]).await.1.is_ok());
}
#[tokio::test]
async fn urls_come_before_excerpts_and_summaries_are_bounded_and_trusted() {
    let s = bind(&["firecrawl"], true);
    for cap in [0, 10, 150, 60000] {
        let hits = (0..20).map(|i| json!({"url":format!("https://example.org/{i}"), "description":"猫".repeat(1200)})).collect::<Vec<_>>();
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
            assert!(out.model_view.contains("https://example.org/1>"))
        }
        if cap > 45000 {
            assert_eq!(out.model_view.matches("https://example.org").count(), 20);
            assert!(!out.model_view.contains(&"猫".repeat(1001)))
        }
    }
}
