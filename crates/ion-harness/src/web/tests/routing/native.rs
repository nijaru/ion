use super::*;
use crate::{
    auth::AuthStore,
    config::{
        Config, Credentials, IonHome, Provider, Route, SearchProvider as Product, SearchSettings,
    },
    routes::ModelBinding,
};
use ion_ai::WireFormat;

mod parity;

fn route(provider: &str) -> Route {
    let mut route = Provider::find(provider).unwrap().route("test-model");
    route.api_key_env = Some("ION_TEST_NO_NATIVE_OVERRIDE_9347".into());
    route
}

struct Fixture {
    _dir: tempfile::TempDir,
    home: IonHome,
    config: Config,
}
impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = IonHome::new(dir.path().join("home"));
        let mut config = Config::default();
        for id in [
            "openai",
            "anthropic",
            "google",
            "meta",
            "deepseek",
            "openrouter",
        ] {
            config.update_route(route(id));
            AuthStore::new(home.clone())
                .save_api_key(id, format!("sk-{id}-secret"))
                .await
                .unwrap();
        }
        Self {
            _dir: dir,
            home,
            config,
        }
    }
    fn models(&self, route: &Route) -> SearchModels {
        let active = ModelBinding::current(&self.home, route)
            .ok()
            .and_then(|b| b.search)
            .or_else(|| SearchTarget::unavailable(route));
        SearchModels::new(&self.home, &self.config, active)
    }
    fn search(&self, active: &Route, ids: &[&str]) -> Search {
        let settings = serde_json::from_value(json!({"providers":ids})).unwrap();
        Search::bind(&settings, Default::default(), self.models(active), |_| None)
    }
}

#[test]
fn codex_never_turns_the_scan_boundary_into_a_shorter_source() {
    let url = format!(
        "https://docs.org/{}",
        "a".repeat(8192 - "https://docs.org/".len())
    );
    let hits = providers::native::parse(
        Product::Codex.adapter().unwrap(),
        &json!({"output":format!("Source: {url}")}),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(hits[0].url, url);
}

#[tokio::test]
async fn explicit_codex_pins_account_and_never_follows_a_replaced_login() {
    let f = Fixture::new().await;
    // Keep the permissions of the private fixture created by AuthStore.
    let path = f.home.path().join("auth.json");
    let login = |account: &str, bearer: &str| {
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        doc["openai_codex"] = json!({"access_token":bearer, "account_id":account,
            "expires_at":4_000_000_000u64, "refresh_token":"", "generation":1});
        std::fs::write(&path, doc.to_string()).unwrap();
    };
    login("first-account", "first-bearer");
    let search = || f.search(&route("google"), &["openai-codex", "firecrawl"]);
    let first = search();
    let input = json!({"query":"test"});
    let (calls, err) = script(
        &first,
        input.clone(),
        vec![response(
            200,
            json!({"id":"first-bearer", "results":[{"url":"https://docs.org"}]}),
        )],
    )
    .await;
    assert_eq!(calls[0].headers()["authorization"], "Bearer first-bearer");
    assert_eq!(calls[0].headers()["chatgpt-account-id"], "first-account");
    assert!(calls[0].url().path().ends_with("/alpha/search"));
    assert!(!err.unwrap_err().to_string().contains("first-bearer"));
    login("second-account", "second-bearer");
    let second = search();
    assert_ne!(first.execution_identity(), second.execution_identity());
    assert!(!second.execution_identity().contains("second-account"));
    let (calls, out) = script(&first, input.clone(), vec![fire()]).await;
    assert!(out.is_ok() && calls.len() == 1);
    assert_eq!(calls[0].url().host_str(), Some("api.firecrawl.dev"));
    assert!(!calls[0].headers().contains_key("authorization"));
    AuthStore::new(f.home.clone()).logout().await.unwrap();
    let (calls, _) = script(&second, input, vec![fire()]).await;
    assert_eq!(calls[0].url().host_str(), Some("api.firecrawl.dev"));
}

fn sse(events: &[Value]) -> Response {
    let stream = events
        .iter()
        .map(|event| format!("data: {event}\r\n\r\n"))
        .collect::<String>();
    http::Response::builder().body(stream).unwrap().into()
}

#[tokio::test]
async fn responses_stream_requires_completion_and_merges_citations_before_limit() {
    let f = Fixture::new().await;
    let s = f.search(&route("openai"), &["native", "firecrawl"]);
    let input = json!({"query":"rust", "max_results":1,"domains":{"include":["docs.org"],"exclude":["old.docs.org"]}});
    let call = json!({"type":"response.output_item.done","item":{"type":"web_search_call","status":"completed","action":{"sources":[
        {"url":"https://docs.org/b"}, {"url":"https://docs.org/a?utm_source=openai","snippet":"source text","publishedDate":"2026-01-01"}]}}});
    let answer = json!({"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"not evidence","annotations":[
        {"type":"url_citation","url":"https://old.docs.org/a"}, {"type":"url_citation","url":"https://docs.org/a","title":"Guide"}]}]}});
    let done = json!({"type":"response.completed","response":{"id":"resp-123", "usage":{"total_tokens":21}}});
    let (calls, out) = script(&s, input.clone(), vec![sse(&[call.clone(), answer, done])]).await;
    assert_eq!(calls.len(), 1);
    let req = &calls[0];
    assert_eq!(req.url().as_str(), "https://api.openai.com/v1/responses");
    assert_eq!(req.headers()["authorization"], "Bearer sk-openai-secret");
    assert!(req.headers()["authorization"].is_sensitive());
    assert_eq!(req.headers()["accept"], "text/event-stream");
    let body = payload(req);
    assert_eq!(body["model"], "test-model");
    assert_eq!(
        body["tools"],
        json!([{"type":"web_search","filters":{"allowed_domains":["docs.org"],"blocked_domains":["old.docs.org"]}}])
    );
    assert_eq!(body["include"], json!(["web_search_call.action.sources"]));
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["tool_choice"], "required");
    let text = out.unwrap().model_view;
    for expected in [
        "Provider: openai",
        "<https://docs.org/a>",
        "Guide",
        "source text",
        "2026-01-01",
        "total_tokens=21",
        "resp-123",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    for absent in [
        "not evidence",
        "utm_source",
        "/b>",
        "old.docs.org",
        "secret",
    ] {
        assert!(!text.contains(absent));
    }
    for reply in [
        sse(std::slice::from_ref(&call)),
        sse(&[
            call.clone(),
            json!({"type":"response.failed","message":"sk-openai-secret"}),
        ]),
        response(200, json!({"status":"incomplete","output":[call["item"]]})),
        response(
            200,
            json!({"status":"completed","output":[{"type":"web_search_call", "status":"failed"}]}),
        ),
        response(200, json!({"status":"completed","output":[]})),
    ] {
        let (calls, err) = script(&s, input.clone(), vec![reply]).await;
        assert_eq!(calls.len(), 1);
        assert!(!err.unwrap_err().to_string().contains("secret"));
    }
}

#[tokio::test]
async fn anthropic_uses_only_api_keys_and_keeps_partial_evidence_not_encrypted_results() {
    let f = Fixture::new().await;
    let active = route("anthropic");
    let s = f.search(&active, &["native", "firecrawl"]);
    let reply = json!({"stop_reason":"pause_turn", "content":[
        {"type":"web_search_tool_result","content":[{"url":"https://docs.org/a","title":"docs","encrypted_content":"opaque"}]},
        {"type":"text","text":"not evidence","citations":[{"type":"web_search_result_location","url":"https://docs.org/a","cited_text":"cited passage"}]}],
        "usage":{"input_tokens":7,"server_tool_use":{"web_search_requests":2}}});
    for (filter, field, domain) in [
        ("include", "allowed_domains", "docs.org"),
        ("exclude", "blocked_domains", "other.org"),
    ] {
        let (calls, out) = script(
            &s,
            json!({"query":"test", "domains":{filter:[domain]}}),
            vec![response(200, reply.clone())],
        )
        .await;
        let req = &calls[0];
        assert_eq!(req.url().as_str(), "https://api.anthropic.com/v1/messages");
        assert_eq!(req.headers()["x-api-key"], "sk-anthropic-secret");
        assert_eq!(req.headers()["anthropic-version"], "2023-06-01");
        assert!(!req.headers().contains_key("authorization"));
        assert_eq!(
            payload(req)["tools"],
            json!([{"type":"web_search_20250305", "max_uses":10,"name":"web_search",field:[domain]}])
        );
        let text = out.unwrap().model_view;
        assert!(
            text.contains("cited passage")
                && text.contains("partial")
                && text.contains("web_search_requests=2")
        );
        assert!(!text.contains("opaque") && !text.contains("not evidence"));
    }
    let (calls,err) = script(&s,json!({"query":"test"}),vec![response(200,json!({"content":[{"type":"web_search_tool_result","content":{"error_code":"too_many_requests"}}]}))]).await;
    assert!(err.is_err() && calls.len() == 1);
    AuthStore::new(f.home.clone())
        .save_api_key("anthropic", "sk-ant-oat01-subscription".into())
        .await
        .unwrap();
    let (calls, out) = script(&s, json!({"query":"test"}), vec![fire()]).await;
    assert!(out.is_ok());
    assert_eq!(calls[0].url().host_str(), Some("api.firecrawl.dev"));
    assert!(!calls[0].headers().contains_key("x-api-key"));
}

#[tokio::test]
async fn gemini_and_meta_extract_only_web_sources_and_reject_domain_filters() {
    let f = Fixture::new().await;
    for (id, product) in [("google", "gemini"), ("meta", "meta")] {
        let s = f.search(&route(id), &["native", "firecrawl"]);
        let reply = if id == "google" {
            json!({"responseId":"gem-1","usageMetadata":{"totalTokenCount":8}, "candidates":[{"content":{"parts":[{"text":"not evidence"}]},"groundingMetadata":{"webSearchQueries":["a","a"],"groundingChunks":[{"retrievedContext":{"uri":"https://private.org"}},{"web":{"uri":"https://docs.org/a","title":"Guide"}},{"web":{"url":"https://docs.org/a"}}]}}]})
        } else {
            json!({"output":[{"type":"message","content":[{"type":"output_text","text":"not evidence"}]},{"type":"web_search_call","results":[{"type":"text_result","title":"Guide","url":"https://docs.org/a","snippet":"retrieved"}]}]})
        };
        let (calls, out) = script(
            &s,
            json!({"query":"test","mode":"fresh"}),
            vec![response(200, reply)],
        )
        .await;
        let text = out.unwrap().model_view;
        assert!(text.contains(&format!("Provider: {product}")) && text.contains("Guide"));
        assert_eq!(text.matches("<https://docs.org/a>").count(), 1);
        assert!(!text.contains("private.org") && !text.contains("not evidence"));
        let req = &calls[0];
        if id == "google" {
            assert_eq!(
                req.url().as_str(),
                "https://generativelanguage.googleapis.com/v1beta/models/test-model:generateContent"
            );
            assert_eq!(req.headers()["x-goog-api-key"], "sk-google-secret");
            assert!(!req.headers().contains_key("authorization"));
            assert_eq!(
                payload(req),
                json!({"contents":[{"role":"user","parts":[{"text":"Prefer current sources. test"}]}],"tools":[{"google_search":{}}]})
            );
            assert!(text.contains("totalTokenCount=8") && text.contains("gem-1"));
            assert!(text.contains("Applied: max_results, mode\n"));
        } else {
            assert_eq!(req.url().as_str(), "https://api.meta.ai/v1/responses");
            assert_eq!(req.headers()["authorization"], "Bearer sk-meta-secret");
            assert_eq!(payload(req)["include"], json!(["web_search_call.results"]));
            assert!(text.contains("retrieved"));
            assert!(text.contains("ranking mode not supported"));
            assert!(text.contains("Applied: max_results\n"));
        }
        let (calls, out) = script(
            &s,
            json!({"query":"test","domains":{"include":["docs.org"]}}),
            vec![fire()],
        )
        .await;
        assert!(out.is_ok());
        assert_eq!(calls[0].url().host_str(), Some("api.firecrawl.dev"));
    }
}

#[tokio::test]
async fn google_redirect_probes_are_deduplicated_bounded_and_never_carry_credentials() {
    let f = Fixture::new().await;
    let s = f.search(&route("meta"), &["gemini"]);
    let redirect = "https://vertexaisearch.cloud.google.com/grounding-api-redirect/1";
    let other = "https://vertexaisearch.cloud.google.com/grounding-api-redirect/2";
    let untrusted = "https://example.org/grounding-api-redirect/3";
    let reply = json!({"candidates":[{"groundingMetadata":{"groundingChunks":[
        {"web":{"uri":redirect}}, {"web":{"uri":redirect}}, {"web":{"uri":other}}, {"web":{"uri":untrusted}}
    ]}}]});
    let redirect_to = |target| {
        http::Response::builder()
            .status(302)
            .header("location", target)
            .body(String::new())
            .unwrap()
            .into()
    };
    let (calls, out) = script(
        &s,
        json!({"query":"test"}),
        vec![
            response(200, reply),
            redirect_to("https://docs.org/a"),
            redirect_to("http://localhost/private"),
        ],
    )
    .await;
    assert_eq!(calls.len(), 3);
    for call in &calls[1..] {
        assert_eq!(call.method(), reqwest::Method::HEAD);
        assert!(call.headers().is_empty());
        assert_eq!(
            call.url().host_str(),
            Some("vertexaisearch.cloud.google.com")
        );
    }
    let text = out.unwrap().model_view;
    assert_eq!(text.matches("https://docs.org/a").count(), 1);
    assert!(text.contains(&format!("Grounding: <{redirect}>")));
    assert!(text.contains(other) && text.contains(untrusted) && !text.contains("localhost"));
}

#[tokio::test]
async fn inherited_explicit_route_survives_native_model_mismatch_without_duplicate_sends() {
    let f = Fixture::new().await;
    let search = f.search(&route("openai"), &["native", "openai"]);
    let input = Request::parse(json!({"query":"test"})).unwrap();
    for provider in ["openai", "google"] {
        let active = ion_ai::ModelRef {
            provider: ion_ai::ProviderId(provider.into()),
            model: ion_ai::ModelId("test-model".into()),
        };
        let calls = RefCell::new(Vec::new());
        let start = Instant::now();
        let err = search
            .route(&input, &ctx(50000), Some(&active), start, async |_, req| {
                calls.borrow_mut().push(req);
                Ok(response(401, json!({})))
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string().contains("native: unsupported active model"),
            provider == "google",
            "{err}"
        );
        let calls = calls.into_inner();
        assert_eq!(calls.len(), 1, "{provider}: {err}");
        assert_eq!(calls[0].url().host_str(), Some("api.openai.com"));
    }
}

#[tokio::test]
async fn explicit_models_skip_incompatible_routes_and_never_repeat_or_relax_constraints() {
    let f = Fixture::new().await;
    let mut proxy = Route::new("local", "gemini-3.1-pro-preview", "http://localhost:1234");
    proxy.wire = WireFormat::Gemini;
    let mut wrong_wire = route("google");
    wrong_wire.wire = WireFormat::ChatCompletions;
    let mut wrong_router = route("openrouter");
    wrong_router.wire = WireFormat::Responses;
    for active in [
        proxy.clone(),
        wrong_wire,
        wrong_router,
        Route::new(
            "desktop",
            "deepseek/deepseek-chat",
            "http://localhost:8000/v1",
        ),
        Route::new(
            "ollama",
            "openrouter/google/gemini",
            "http://localhost:11434/v1",
        ),
    ] {
        let s = f.search(&active, &["native"]);
        let (calls, err) = script(&s, json!({"query":"test"}), vec![]).await;
        assert!(calls.is_empty());
        let message = err.unwrap_err().to_string();
        assert!(
            message.contains(&format!(
                "native: {} does not support native web search; configure a provider in /settings",
                active.provider
            )),
            "{message}"
        );
    }
    let s = f.search(&proxy, &["native", "gemini", "meta", "anthropic", "openai"]);
    let input =
        json!({"query":"test","domains":{"include":["docs.org"],"exclude":["old.docs.org"]}});
    let (calls,out) = script(&s,input,vec![response(200,json!({"status":"completed","output":[{"type":"web_search_call","sources":[{"url":"https://docs.org/"}]}]}))]).await;
    assert!(out.is_ok() && calls.len() == 1);
    assert_eq!(
        calls[0].headers()["authorization"],
        "Bearer sk-openai-secret"
    );
    assert_eq!(payload(&calls[0])["model"], "test-model");
    let (calls, err) = script(
        &s,
        json!({"query":"test","date_range":{"from":"2026-01-01"}}),
        vec![],
    )
    .await;
    assert!(calls.is_empty() && err.is_err());
    let s = f.search(
        &route("google"),
        &["native", "gemini", "anthropic", "meta", "firecrawl"],
    );
    let (calls, out) = script(
        &s,
        json!({"query":"test"}),
        vec![
            response(401, json!({})),
            response(403, json!({})),
            response(429, json!({})),
            fire(),
        ],
    )
    .await;
    assert_eq!(calls.len(), 4);
    assert!(
        out.unwrap()
            .model_view
            .contains("gemini → anthropic → meta → firecrawl")
    );
    for (code, body) in [
        (429, json!({"usageMetadata":{"totalTokenCount":0}})),
        (401, json!({"usage":{"input_tokens":0}})),
        (402, json!({})),
        (503, json!({})),
        (200, json!({"promptFeedback":{"blockReason":"blocked"}})),
    ] {
        let (calls, err) = script(&s, json!({"query":"test"}), vec![response(code, body)]).await;
        assert!(calls.len() == 1 && err.is_err());
    }
}

#[tokio::test]
async fn native_deepseek_uses_the_active_key_with_the_standalone_search_api() {
    let f = Fixture::new().await;
    let active = route("deepseek");
    let s = Search::bind(
        &SearchSettings::default(),
        Default::default(),
        f.models(&active),
        |_| panic!("native must not look up direct search keys"),
    );
    let status = s.models.status(SearchSettings::default());
    assert_eq!(status.chain(), "Native (DeepSeek)");
    assert!(status.describe(Product::DeepSeek).is_none());
    let input = json!({"query":"rust", "max_results":3, "mode":"fresh",
        "domains":{"include":["docs.org"], "exclude":["old.docs.org"]},
        "date_range":{"from":"2025-01-01", "to":"2025-01-31"}});
    let reply = json!({"results":[
        {"url":"https://docs.org/a","summary":"source summary","date":"2025-01-08"},
        {"url":"https://old.docs.org/b"}, {"url":"https://docs.org/c","date":"2024-01-01"}
    ]});
    let (calls, out) = script(&s, input.clone(), vec![response(200, reply)]).await;
    let req = &calls[0];
    assert_eq!(
        req.url().as_str(),
        "https://api.deepseek.com/v1/tools/search"
    );
    assert_eq!(req.headers()["authorization"], "Bearer sk-deepseek-secret");
    assert!(req.headers()["authorization"].is_sensitive());
    assert_eq!(
        payload(req),
        json!({"query":"rust site:docs.org -site:old.docs.org after:2024-12-31 before:2025-02-01","count":3,"need_content":false})
    );
    let text = out.unwrap().model_view;
    assert!(
        text.contains("Provider: deepseek") && text.contains("Provider summary: source summary")
    );
    assert!(text.contains("ranking mode not supported") && text.contains("Removed 2 results"));
    let (calls, err) = script(&s, json!({"query":"x".repeat(129)}), vec![]).await;
    assert!(calls.is_empty() && err.unwrap_err().to_string().contains("128 characters"));
    AuthStore::new(f.home.clone())
        .remove_api_key("deepseek")
        .await
        .unwrap();
    let (calls, err) = script(&s, input, vec![]).await;
    assert!(calls.is_empty() && err.unwrap_err().to_string().contains("missing credential"));
}

#[tokio::test]
async fn openrouter_uses_selected_chat_model_and_only_structured_citations() {
    let f = Fixture::new().await;
    let active = route("openrouter").for_model("google/gemini", None);
    let reply = json!({"id":"gen-123", "usage":{"cost":0.002}, "choices":[{"message":{
        "content":"not evidence https://made-up.org", "annotations":[
            {"type":"other", "url_citation":{"url":"https://unrelated.org"}},
            {"type":"url_citation", "url_citation":{"url":"https://docs.org/a", "title":"Guide"}},
            {"type":"url_citation", "url_citation":{"url":"https://docs.org/a#top", "content":"Source passage"}},
            {"type":"url_citation", "url_citation":{"url":"http://localhost/private"}},
            {"type":"url_citation", "url_citation":{"url":"https://docs.org/b", "title":"Reference"}}
        ]}}, {"message":{"annotations":[{"type":"url_citation", "url_citation":{"url":"https://other.org"}}]}}]});
    for (model, product, expected) in [
        (&active, "native", "google/gemini"),
        (&active, "openrouter", "google/gemini"),
        (&route("openai"), "openrouter", "test-model"),
    ] {
        let s = f.search(model, &[product]);
        let (calls, out) = script(
            &s,
            json!({"query":"rust", "max_results":2, "mode":"keyword"}),
            vec![response(200, reply.clone())],
        )
        .await;
        let req = &calls[0];
        assert_eq!(
            req.url().as_str(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(
            req.headers()["authorization"],
            "Bearer sk-openrouter-secret"
        );
        assert!(req.headers()["authorization"].is_sensitive());
        let body = payload(req);
        assert_eq!(body["model"], expected);
        assert_eq!(
            body["messages"][1],
            json!({"role":"user", "content":"rust"})
        );
        assert_eq!(body["plugins"], json!([{"id":"web", "max_results":2}]));
        let out = out.unwrap();
        assert!(
            out.evidence
                .preview()
                .unwrap()
                .starts_with("2 results · openrouter · $0.002 · 2 warnings · ")
        );
        let text = out.model_view;
        assert!(text.contains("<https://docs.org/a> Guide — Provider excerpt: Source passage"));
        assert!(
            text.contains("<https://docs.org/b> Reference") && text.contains("Request ID: gen-123")
        );
        assert!(text.contains("ranking mode not supported"));
        for absent in [
            "not evidence",
            "made-up",
            "unrelated",
            "localhost",
            "other.org",
            "secret",
        ] {
            assert!(!text.contains(absent), "{text}");
        }
    }
}

#[tokio::test]
async fn openrouter_skips_hard_filters_and_never_retries_ambiguous_results() {
    let f = Fixture::new().await;
    let active = route("openrouter");
    let native = f.search(&active, &["native"]);
    for (filter, reason) in [
        (
            json!({"query":"rust","domains":{"include":["docs.org"]}}),
            "domains",
        ),
        (
            json!({"query":"rust","domains":{"exclude":["docs.org"]}}),
            "domains",
        ),
        (
            json!({"query":"rust","date_range":{"from":"2025-01-01"}}),
            "dates",
        ),
    ] {
        let (calls, err) = script(&native, filter, vec![]).await;
        assert!(
            calls.is_empty()
                && err
                    .unwrap_err()
                    .to_string()
                    .contains(&format!("openrouter: cannot filter {reason}"))
        );
    }
    let s = f.search(&active, &["native", "openrouter", "firecrawl"]);
    let (calls, out) = script(
        &s,
        json!({"query":"rust", "domains":{"include":["docs.org"]}}),
        vec![fire()],
    )
    .await;
    assert!(out.is_ok() && calls.len() == 1);
    assert_eq!(calls[0].url().host_str(), Some("api.firecrawl.dev"));
    assert!(!calls[0].headers().contains_key("authorization"));
    let (calls, out) = script(
        &s,
        json!({"query":"rust"}),
        vec![response(401, json!({})), fire()],
    )
    .await;
    assert!(out.is_ok() && calls.len() == 2);
    assert_eq!(calls[1].url().host_str(), Some("api.firecrawl.dev"));
    for reply in [
        response(
            200,
            json!({"choices":[{"message":{"content":"https://made-up.org"}}]}),
        ),
        response(
            200,
            json!({"choices":[{"message":{"annotations":[{"type":"url_citation", "url_citation":{"url":"https://docs.org", "content":"sk-openrouter-secret"}}]}}]}),
        ),
        response(429, json!({"usage":{"cost":0}})),
    ] {
        let (calls, err) = script(&s, json!({"query":"rust"}), vec![reply]).await;
        let message = err.unwrap_err().to_string();
        assert_eq!(calls.len(), 1);
        assert!(!message.contains("made-up") && !message.contains("secret"));
    }
}

#[tokio::test]
async fn credential_rotation_logout_and_provider_changes_cannot_reuse_an_old_key() {
    let f = Fixture::new().await;
    let settings = SearchSettings::default();
    let active = route("openai");
    let s = f.search(&active, &["native"]);
    let store = AuthStore::new(f.home.clone());
    let id = s.execution_identity();
    store
        .save_api_key("openai", "sk-rotated-secret".into())
        .await
        .unwrap();
    let (calls,err) = script(&s,json!({"query":"test"}),vec![response(200,json!({"status":"completed","output":[{"type":"web_search_call","results":[{"url":"https://docs.org","title":"sk-rotated-secret"}]}]}))]).await;
    assert_eq!(
        calls[0].headers()["authorization"],
        "Bearer sk-rotated-secret"
    );
    assert!(!err.unwrap_err().to_string().contains("secret"));
    assert_eq!(id, f.search(&active, &["native"]).execution_identity());
    assert_ne!(
        id,
        f.search(&route("google"), &["native"]).execution_identity()
    );
    store.remove_api_key("openai").await.unwrap();
    let (calls, err) = script(&s, json!({"query":"test"}), vec![]).await;
    assert!(calls.is_empty() && err.unwrap_err().to_string().contains("missing credential"));
    let mut models = s.models.clone();
    models.refresh("openai", None, Credentials::EnvironmentOnly);
    let status = models.status(settings);
    let text = status.describe(Product::Native).unwrap();
    assert!(
        text.contains("missing credential")
            && text.contains("openai/test-model")
            && text.contains("responses")
            && text.contains("https://api.openai.com/v1")
    );
    assert!(!text.contains("secret"));
}
