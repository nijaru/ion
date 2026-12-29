#![allow(clippy::unwrap_used)]

use ion_harness::config::{
    Config, ConfigError, IonHome, Pricing, Provider, Route, UiSettings, catalog_models,
    default_model,
};

#[test]
fn acp_providers_round_trip_as_argv_without_http_settings() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let path = dir.path().join("config.json");
    let peer = json!({"id":"peer","command":["/path with spaces/agent","--stdio"],"models_command":["list","--tsv"]});
    let cfg = json!({"acp":[peer,{"id":"antigravity"},{"id":"other","command":["agent"]}]});
    std::fs::write(&path, cfg.to_string()).unwrap();
    let before = home.load().unwrap();
    assert_eq!(before.acp_providers(), before.acp);
    assert_eq!(before.acp[1].command, ["agy", "acp"]);
    assert_eq!(
        before.acp[1].models_command.as_ref().unwrap(),
        &["agy", "models"]
    );
    assert!(before.acp[2].models_command.is_none());
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.select_route(Route::new("local", "m", "http://localhost/v1"));
        Ok(())
    })
    .unwrap();
    let after = home.load().unwrap();
    assert_eq!(before.acp, after.acp);
    assert_eq!(serde_json::to_value(&after).unwrap()["acp"][0], peer);
    assert!(after.bound_route("peer", "m").is_none());
    assert!(
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.select_route(Route::new("peer", "m", "http://localhost/v1"));
            Ok(())
        })
        .is_err()
    );
    for bad in [
        json!([peer, peer]),
        json!([{"id":"peer"}]),
        json!([{"id":"peer","command":[]}]),
        json!([{"id":"peer","command":["agent"],"models_command":[""]}]),
        json!([{"id":"openai","command":["agent"]}]),
        json!([{"id":"ion","command":["agent"]}]),
        json!([{"id":"peer","command":["agent"],"endpoint":"http://localhost"}]),
        json!([["peer", ["agent"], null]]),
    ] {
        std::fs::write(&path, json!({"acp":bad}).to_string()).unwrap();
        assert!(home.load().is_err(), "{bad}");
    }
    assert!(
        serde_json::from_str::<Config>(
            r#"{"acp":[{"id":"peer","command":["a"],"command":["b"]}]}"#
        )
        .is_err()
    );
}

#[test]
fn disabling_a_peer_clears_only_its_owned_preferences() {
    use ion_harness::config::AcpProvider;
    let mut cfg = Config {
        acp: vec![AcpProvider::antigravity("agy")],
        default_model: Some("antigravity/neon".into()),
        last_model: Some("local/one".into()),
        enabled_models: vec![
            "antigravity/*".into(),
            "local/one".into(),
            "other/antigravity/neon".into(),
        ],
        ..Config::default()
    };
    cfg.set_acp_effort("antigravity/neon", Some(ion_ai::Effort::High));
    cfg.disable_acp("antigravity");
    assert!(cfg.acp.is_empty() && cfg.acp_preferences.is_empty());
    assert_eq!(cfg.default_model, None);
    assert_eq!(cfg.last_model.as_deref(), Some("local/one"));
    assert_eq!(cfg.enabled_models, ["local/one", "other/antigravity/neon"]);
}

#[test]
fn enabled_efforts_are_checked_per_saved_model() {
    use ion_ai::Effort::{High, Low, Max, Medium};
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let mut route = Route::new("local", "one", "http://localhost/v1");
    route.default_effort = Some(High);
    for levels in [vec![], vec![High, High], vec![Max, High], vec![Low]] {
        route.enabled_efforts = Some(levels);
        let err = home
            .update_config::<_, ConfigError>(|cfg| {
                cfg.select_route(route.clone());
                Ok(())
            })
            .unwrap_err();
        assert!(err.to_string().contains("enabled_efforts"), "{err}");
    }
    route.enabled_efforts = Some(vec![High, Low]);
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.select_route(route.clone());
        cfg.update_route(route.for_model("two", None));
        Ok(())
    })
    .unwrap();
    let cfg = home.load().unwrap();
    assert_eq!(
        cfg.active().unwrap().efforts().levels().collect::<Vec<_>>(),
        [Low, High]
    );
    assert!(cfg.route("local", "two").unwrap().supports_effort(Medium));
}

#[test]
fn settings_require_objects_even_when_positional_values_would_fit() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let path = home.path().join("config.json");
    let valid = json!({
        "providers": [{
            "id":"lab", "endpoint":"http://localhost/v1", "wire":"chat",
            "models":[{"id":"test","pricing":{"input":1,"output":2}}]
        }],
        "ui": {}, "compaction": {}, "worktree": {},
        "enabled_models":["lab/*"], "default_tools":[]
    });
    for (pointer, array) in [
        ("", json!([])),
        ("/ui", json!([])),
        ("/worktree", json!([true, null])),
        ("/compaction", json!([])),
        (
            "/providers/0",
            json!(["lab","http://localhost/v1","chat",null,null,[{"id":"test"}]]),
        ),
        (
            "/providers/0/models/0",
            json!(["test", null, null, null, null]),
        ),
        ("/providers/0/models/0/pricing", json!([1, 2, 0, 0])),
    ] {
        let mut invalid = valid.clone();
        *invalid.pointer_mut(pointer).unwrap() = array;
        let bytes = serde_json::to_vec(&invalid).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let err = home.load().unwrap_err().to_string();
        assert!(
            err.contains("object") && err.contains("line 1 column"),
            "{pointer}: {err}"
        );
        assert!(
            serde_json::from_value::<Config>(invalid).is_err(),
            "{pointer}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    std::fs::write(&path, valid.to_string()).unwrap();
    assert_eq!(home.load().unwrap().enabled_models, ["lab/*"]);
    let duplicate = r#"{"ui":{"fullscreen":true,"fullscreen":false}}"#;
    assert!(
        serde_json::from_str::<Config>(duplicate)
            .unwrap_err()
            .to_string()
            .contains("duplicate field")
    );
}

#[test]
fn json_configs_accept_a_leading_utf8_bom() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    std::fs::write(
        home.path().join("config.json"),
        "\u{feff}{\"cache_retention\":\"long\"}",
    )
    .unwrap();
    assert_eq!(
        home.load().unwrap().cache_retention,
        ion_ai::CacheRetention::Long
    );
    std::fs::write(
        home.path().join("mcp.json"),
        "\u{feff}{\"servers\":{\"local\":{\"command\":\"mcp-server\"}}}",
    )
    .unwrap();
    ion_harness::mcp::McpConfig::load(&home).unwrap();
}

#[test]
fn cache_retention_defaults_to_short_and_round_trips() {
    use ion_ai::CacheRetention;
    let cfg: Config = serde_json::from_str("{}").unwrap();
    assert_eq!(cfg.cache_retention, CacheRetention::Short);
    for mode in ["none", "short", "long"] {
        let cfg: Config =
            serde_json::from_value(serde_json::json!({"cache_retention":mode})).unwrap();
        assert_eq!(serde_json::to_value(cfg).unwrap()["cache_retention"], mode);
    }
    assert!(serde_json::from_str::<Config>(r#"{"cache_retention":"forever"}"#).is_err());
}

#[test]
fn curated_catalogs_define_defaults_and_context_windows() {
    for (provider, default, window) in [
        ("openai-codex", "gpt-6.2-sol", 500_000),
        ("anthropic", "claude-opus-4-8", 1_000_000),
        ("openai", "gpt-5.5", 400_000),
        ("google", "gemini-3.1-pro-preview", 1_048_576),
    ] {
        assert_eq!(default_model(provider), Some(default));
        assert_eq!(
            Provider::find(provider)
                .unwrap()
                .route(default)
                .effective_context_window(),
            Some(window)
        );
    }
    assert!(catalog_models("local").is_empty());
    assert_eq!(default_model("local"), None);
}

#[test]
fn deepseek_and_openrouter_routes_carry_curated_wire_and_metadata() {
    use ion_ai::{Effort, http::WireFormat};

    for provider in &ion_harness::config::PROVIDERS {
        let models = catalog_models(provider.id);
        let default = default_model(provider.id).unwrap();
        assert!(models.iter().any(|m| m.id == default));
        for model in models {
            let route = provider.route(model.id);
            assert_eq!(route.effective_context_window(), Some(model.context_window));
            assert!(route.supports_effort(Effort::Off) || !route.supported_efforts().is_empty());
        }
    }
    let deepseek = Provider::find("deepseek").unwrap();
    let flash = deepseek.route("deepseek-flash");
    assert_eq!(flash.chat_token_field.as_deref(), Some("max_tokens"));
    assert_eq!(flash.credential_env(), Some("DEEPSEEK_API_KEY"));
    assert_eq!(flash.effective_pricing().unwrap().input, 0.30);
    assert_eq!(flash.effective_pricing().unwrap().output, 1.20);
    assert_eq!(flash.effective_pricing().unwrap().cache_read, 0.006);
    assert_eq!(
        flash.supported_efforts(),
        [Effort::Low, Effort::High, Effort::Max]
    );
    assert!(flash.supports_effort(Effort::Off));
    let pro = deepseek.route("deepseek-v4-pro");
    assert_eq!(pro.effective_pricing().unwrap().input, 1.32);
    assert_eq!(pro.supported_efforts(), [Effort::High, Effort::Max]);
    assert!(pro.supports_effort(Effort::Off));

    let openrouter = Provider::find("openrouter").unwrap();
    assert_eq!(openrouter.wire, WireFormat::ChatCompletions);
    assert_eq!(openrouter.endpoint, "https://openrouter.ai/api/v1");
    assert_eq!(openrouter.api_key_env, Some("OPENROUTER_API_KEY"));
    let kimi = openrouter.route("moonshotai/kimi-k2.7-code");
    assert_eq!(kimi.chat_token_field, None);
    assert_eq!(kimi.credential_env(), Some("OPENROUTER_API_KEY"));
    assert_eq!(kimi.effective_context_window(), Some(262_144));
    assert_eq!(kimi.effective_pricing().unwrap().input, 0.63);
    assert_eq!(
        kimi.supported_efforts(),
        [Effort::Minimal, Effort::Low, Effort::Medium, Effort::High]
    );
    assert!(!kimi.supports_effort(Effort::Off));
    let gpt_pro = openrouter.route("openai/gpt-5.5-pro");
    assert_eq!(
        gpt_pro.supported_efforts(),
        [Effort::Medium, Effort::High, Effort::XHigh]
    );
    assert!(!gpt_pro.supports_effort(Effort::Off));
    let chat = openrouter.route("deepseek/deepseek-chat");
    assert!(chat.supported_efforts().is_empty());
    assert!(chat.supports_effort(Effort::Off));
    let terra = openrouter.route("openai/gpt-5.6-terra");
    assert_eq!(
        terra.supported_efforts(),
        [Effort::Low, Effort::Medium, Effort::High, Effort::XHigh]
    );
    assert!(terra.supports_effort(Effort::Off));
}

#[test]
fn saved_tool_errors_locate_the_exact_entry_on_load_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let path = dir.path().join("config.json");
    for (entry, token) in [
        ("+read,+bogus", "+bogus"),
        ("read", "read"),
        ("", ""),
        ("-", "-"),
    ] {
        let tools = vec!["-write".to_owned(), entry.to_owned()];
        let err = home
            .update_config::<_, ConfigError>(|cfg| {
                cfg.default_tools = tools.clone();
                Ok(())
            })
            .unwrap_err();
        let expected = format!("{}: default_tools[1]: {token:?}", path.display());
        assert!(err.to_string().contains(&expected), "{err}");
        std::fs::write(
            &path,
            serde_json::json!({"default_tools": tools}).to_string(),
        )
        .unwrap();
        let err = home.load().unwrap_err();
        assert!(err.to_string().contains(&expected), "{err}");
        std::fs::remove_file(&path).unwrap();
    }
}

#[cfg(feature = "code-mode")]
#[test]
fn editing_code_mode_presets_preserves_other_choices() {
    let mut cfg = Config {
        default_tools: vec!["-codemode,+subagent".into()],
        ..Config::default()
    };
    cfg.set_optional_tools(&["codemode"], true);
    assert_eq!(cfg.default_tools, ["+subagent", "+codemode"]);
}

#[test]
fn reported_tools_match_execution_order_and_access() {
    use ion_harness::{Access, SubagentTool, ToolSelection, select_tools};
    use std::sync::Arc;

    for access in [Access::FullAccess, Access::WorkspaceWrite, Access::ReadOnly] {
        for preset in [
            "+find,-bash,+subagent",
            "compact,read,web_fetch,subagent,read",
        ] {
            let cfg = Config {
                access,
                default_tools: vec![preset.into()],
                ..Default::default()
            };
            let tools = select_tools(
                Default::default(),
                ToolSelection {
                    defaults: Some(preset),
                    access,
                    compact: true,
                    ..Default::default()
                },
                vec![Arc::new(SubagentTool::new())],
            )
            .unwrap();
            let actual: Vec<_> = tools.iter().map(|tool| tool.spec().name).collect();
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(
                cfg.effective_tools(&IonHome::new(dir.path().into()))
                    .unwrap()
                    .0,
                actual
            );
        }
    }
}

#[test]
fn file_search_preserves_other_tools_in_both_preset_forms() {
    let mut cfg = Config {
        default_tools: vec!["-grep,+subagent".into()],
        ..Default::default()
    };
    cfg.set_optional_tools(ion_harness::FILE_SEARCH, true);
    assert_eq!(cfg.default_tools, ["+subagent", "+grep", "+find", "+ls"]);
    cfg.set_optional_tools(ion_harness::FILE_SEARCH, false);
    assert_eq!(cfg.default_tools, ["+subagent"]);
    cfg.default_tools = vec!["read,ls".into()];
    cfg.set_optional_tools(ion_harness::FILE_SEARCH, true);
    assert_eq!(cfg.default_tools, ["read", "grep", "find", "ls"]);
    cfg.set_optional_tools(ion_harness::FILE_SEARCH, false);
    assert_eq!(cfg.default_tools, ["read"]);
}

#[test]
fn codemode_is_selectable_and_an_explicit_empty_preset_stays_empty() {
    use std::sync::Arc;

    use ion_harness::{ChildEnv, SubagentTool, ToolSelection, select_tools};

    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    for tool in ["codemode", "+codemode", "-codemode"] {
        let tools = vec![tool.to_owned()];
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.default_tools = tools.clone();
            Ok(())
        })
        .unwrap();
    }
    assert!(dir.path().join("config.json").is_file());
    let mut cfg = Config {
        default_tools: vec!["subagent".into()],
        ..Config::default()
    };
    cfg.set_optional_tools(&["subagent"], false);
    assert_eq!(
        cfg.default_tools,
        [
            "-read",
            "-write",
            "-edit",
            "-bash",
            "-web_search",
            "-web_fetch",
            "-compact"
        ]
    );
    let defaults = cfg.default_tools.join(",");
    let selected = select_tools(
        ChildEnv::default(),
        ToolSelection {
            defaults: Some(&defaults),
            compact: true,
            ..ToolSelection::default()
        },
        vec![Arc::new(SubagentTool::new())],
    )
    .unwrap();
    assert!(selected.is_empty());
}

#[test]
fn empty_model_scope_is_distinct_from_an_invalid_blank_pattern() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let path = dir.path().join("config.json");
    std::fs::write(&path, r#"{"enabled_models":[]}"#).unwrap();
    let err = home
        .update_config::<_, ConfigError>(|cfg| {
            cfg.enabled_models = vec!["local/*".into(), "   ".into()];
            Ok(())
        })
        .unwrap_err();
    assert!(err.to_string().contains("config.json: enabled_models[1]"));
    assert!(home.load().unwrap().enabled_models.is_empty());
    std::fs::write(&path, r#"{"enabled_models":[""]}"#).unwrap();
    assert!(
        home.load()
            .unwrap_err()
            .to_string()
            .contains("config.json: enabled_models[0]")
    );
}

#[test]
fn saved_models_group_by_connection_and_selection_preserves_order() {
    let mut cfg = Config::default();
    let a = Route::new("local", "first", "http://localhost:8000/v1");
    let b = Route::new("local", "vendor/second", &a.endpoint);
    let c = Route::new("local", "third", "http://localhost:8001/v1");
    for route in [&a, &b, &c] {
        cfg.update_route(route.clone());
    }
    assert!(cfg.active().is_none());
    assert_eq!(cfg.providers.len(), 2);
    assert_eq!(cfg.providers[0].models.len(), 2);
    assert_eq!(cfg.providers[1].models.len(), 1);
    cfg.select_route(c.clone());
    cfg.select_route(b.clone());
    assert_eq!(cfg.default_model.as_deref(), Some("local/vendor/second"));
    let cfg: Config = serde_json::from_value(serde_json::to_value(cfg).unwrap()).unwrap();
    assert_eq!(cfg.active(), Some(b.clone()));
    assert_eq!(cfg.routes().collect::<Vec<_>>(), [a, b, c]);
}

#[test]
fn rebinding_moves_only_the_selected_model_and_prunes_empty_connections() {
    let mut cfg = Config::default();
    let base = Route::new("lab", "base", "http://localhost:8000/v1");
    let mut sibling = base.for_model("vendor/sibling:high", None);
    sibling.context_window = Some(128_000);
    cfg.select_route(sibling.clone());
    cfg.update_route(base.clone());
    sibling.api_key_env = Some("LAB_OTHER".into());
    cfg.update_route(sibling.clone());
    assert_eq!(cfg.providers.len(), 2);
    assert_eq!(cfg.active(), Some(sibling.clone()));
    assert_eq!(cfg.route("lab", "base"), Some(base.clone()));
    sibling.api_key_env = None;
    cfg.update_route(sibling.clone());
    assert_eq!(cfg.providers.len(), 1);
    assert_eq!(cfg.active(), Some(sibling.clone()));
    assert_eq!(cfg.routes().collect::<Vec<_>>(), [base, sibling]);
}

#[test]
fn config_rejects_misplaced_metadata_and_invalid_defaults() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let path = dir.path().join("config.json");
    let valid = json!({"providers": [{
        "id": "local", "wire": "chat", "endpoint": "http://localhost/v1",
        "models": [{"id": "test"}]
    }]});
    std::fs::write(&path, valid.to_string()).unwrap();
    assert!(home.load().unwrap().active().is_none());
    for (pointer, value) in [
        ("/active", json!(null)),
        ("/routes", json!([])),
        ("/providers/0/models", json!([])),
        ("/providers/0/context_window", json!(8192)),
        ("/providers/0/models/0/api_key_env", json!("LOCAL_KEY")),
        ("/default_model", json!("test")),
        ("/default_model", json!("local/missing")),
        ("/default_model", json!("local/Test")),
    ] {
        let mut invalid = valid.clone();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        invalid.pointer_mut(parent).unwrap()[key] = value;
        std::fs::write(&path, invalid.to_string()).unwrap();
        assert!(home.load().is_err(), "accepted {invalid}");
    }
    let mut duplicate = valid.clone();
    let mut second = valid["providers"][0].clone();
    second["models"][0]["id"] = json!("second");
    duplicate["providers"].as_array_mut().unwrap().push(second);
    std::fs::write(&path, duplicate.to_string()).unwrap();
    assert!(
        home.load()
            .unwrap_err()
            .to_string()
            .contains("duplicate connection")
    );
    let mut invalid = valid;
    invalid["providers"][0]["endpoint"] = json!("not a URL");
    std::fs::write(&path, invalid.to_string()).unwrap();
    // Inspect and repair an invalid endpoint without using it.
    let cfg = home.load().unwrap();
    let err = home.validate_endpoints(&cfg).unwrap_err().to_string();
    assert!(err.contains("providers[0].models[0]"), "{err}");
}

#[test]
fn duplicate_saved_routes_never_select_an_endpoint_by_list_order() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let path = dir.path().join("config.json");
    let a = Route {
        provider: "local".into(),
        endpoint: "http://localhost:8000/v1".into(),
        ..Provider::find("openai").unwrap().route("vendor/test")
    };
    let duplicate = |cfg: &mut Config| {
        let mut other = cfg.providers[0].clone();
        other.endpoint = "http://localhost:8001/v1".into();
        cfg.providers.push(other);
    };
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.select_route(a.clone());
        Ok(())
    })
    .unwrap();
    let err = home
        .update_config::<_, ConfigError>(|cfg| {
            duplicate(cfg);
            Ok(())
        })
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("duplicate route local/vendor/test")
    );
    let mut cfg = home.load().unwrap();
    assert_eq!(cfg.active(), Some(a.clone()));
    assert_eq!(cfg.routes().collect::<Vec<_>>(), [a]);
    duplicate(&mut cfg);
    cfg.providers.reverse();
    std::fs::write(&path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    let err = home.load().unwrap_err().to_string();
    assert!(
        err.contains("config.json") && err.contains("duplicate route local/vendor/test"),
        "{err}"
    );
}

#[test]
fn route_metadata_round_trips_and_overrides_cloud_defaults() {
    let route = Provider::find("openai").unwrap().route("gpt-5-mini");
    assert_eq!(route.effective_context_window(), Some(400_000));
    assert_eq!(route.effective_pricing().unwrap().input, 0.25);
    let mut cfg = Config::default();
    cfg.select_route(route);
    let mut saved = serde_json::to_value(cfg).unwrap();
    let json = &mut saved["providers"][0]["models"][0];
    assert!(json.get("context_window").is_none());
    assert!(json.get("pricing").is_none());
    json["context_window"] = 262_144.into();
    json["pricing"] = serde_json::json!({"input": 1.5, "output": 2.0});
    let cfg: Config = serde_json::from_value(saved).unwrap();
    let route = cfg.active().unwrap();
    let price = Pricing {
        input: 1.5,
        output: 2.0,
        cache_read: 0.0,
        cache_write: 0.0,
    };
    assert_eq!(route.effective_context_window(), Some(262_144));
    assert_eq!(route.effective_pricing(), Some(price));
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.select_route(route.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(home.load().unwrap().active(), Some(route));

    for (provider, model, win) in [
        ("anthropic", "claude-sonnet-4-5", 200_000),
        ("google", "models/gemini-2.5-pro", 1_048_576),
        ("openai", "o4-mini", 200_000),
    ] {
        let r = Provider::find(provider).unwrap().route(model);
        assert_eq!(r.effective_context_window(), Some(win));
        assert!(r.effective_pricing().is_some());
    }
    let local = Route::new("local", "gpt-5-mini", "http://127.0.0.1:8000/v1");
    assert_eq!(
        (local.effective_context_window(), local.effective_pricing()),
        (None, None)
    );
}

#[test]
fn route_metadata_rejects_invalid_windows_and_every_invalid_rate() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let mut route = Provider::find("openai").unwrap().route("gpt-5");
    route.context_window = Some(0);
    assert_eq!(route.effective_context_window(), None);
    assert!(
        matches!(home.route_credential(&route), Err(ConfigError::Route(s)) if s.contains("context window"))
    );
    route.context_window = None;
    for n in [-0.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for i in 0..4 {
            let mut rates = [0.0; 4];
            rates[i] = n;
            let [input, output, cache_read, cache_write] = rates;
            route.pricing = Some(Pricing {
                input,
                output,
                cache_read,
                cache_write,
            });
            assert!(
                matches!(home.route_credential(&route), Err(ConfigError::Route(s)) if s.contains("pricing"))
            );
        }
    }
}

#[tokio::test]
async fn picker_checks_each_route_but_never_binds_a_request_to_old_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let store = ion_harness::auth::AuthStore::new(home.clone());
    let local = Route::new("lab", "one", "http://localhost/v1");
    let lan = Route::new("lab", "two", "http://192.168.1.2/v1");
    store.save_api_key("lab", "fixture".into()).await.unwrap();
    let resolve = home.catalog_resolver();
    assert_eq!(resolve(&local).unwrap().api_key.as_deref(), Some("fixture"));
    assert!(resolve(&lan).is_none());
    assert!(resolve(&local.for_model("", None)).is_none());

    store.remove_api_key("lab").await.unwrap();
    assert!(resolve(&lan).is_none());
    assert!(home.resolve_endpoint(&lan).unwrap().api_key.is_none());
    assert!(home.catalog_resolver()(&lan).is_some());
}

#[test]
fn api_key_login_checks_every_route_that_would_receive_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().into());
    let lan = Route {
        provider: "local".into(),
        endpoint: "http://192.168.1.2/v1".into(),
        ..Provider::find("openai").unwrap().route("test")
    };
    home.update_config::<_, ConfigError>(|cfg| {
        for (i, endpoint) in [
            "http://localhost/v1",
            "http://127.0.0.1/v1",
            "http://[::1]/v1",
            "https://192.168.1.2/v1",
        ]
        .into_iter()
        .enumerate()
        {
            cfg.select_route(Route {
                model: format!("test-{i}"),
                endpoint: endpoint.into(),
                ..lan.clone()
            });
        }
        Ok(())
    })
    .unwrap();
    home.validate_api_key_login("local").unwrap();
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.update_route(lan);
        Ok(())
    })
    .unwrap();
    assert!(
        matches!(home.validate_api_key_login("local"), Err(ConfigError::Route(s)) if s.contains("HTTPS"))
    );
    home.validate_api_key_login("openai").unwrap();
}

#[test]
fn ui_settings_default_each_field_and_round_trip_through_config_json() {
    for (json, group_tools, inline_diffs, show_tokens, show_cache_hit) in [
        ("{}", true, false, false, false),
        (r#"{"ui":{}}"#, true, false, false, false),
        (
            r#"{"ui":{"group_tools":false}}"#,
            false,
            false,
            false,
            false,
        ),
        (r#"{"ui":{"inline_diffs":true}}"#, true, true, false, false),
        (r#"{"ui":{"show_tokens":true}}"#, true, false, true, false),
        (
            r#"{"ui":{"show_cache_hit":true}}"#,
            true,
            false,
            false,
            true,
        ),
    ] {
        let cfg: Config = serde_json::from_str(json).unwrap();
        assert_eq!(
            cfg.ui,
            UiSettings {
                input_history: true,
                group_tools,
                inline_diffs,
                show_tokens,
                show_cache_hit,
                show_ttft: false,
                show_tps: false,
                show_thinking: false,
                fullscreen: false,
            }
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    for group_tools in [true, false] {
        for inline_diffs in [true, false] {
            let ui = UiSettings {
                input_history: true,
                group_tools,
                inline_diffs,
                show_tokens: !group_tools,
                show_cache_hit: !inline_diffs,
                show_ttft: true,
                show_tps: true,
                show_thinking: !group_tools,
                fullscreen: inline_diffs,
            };
            home.update_config::<_, ConfigError>(|cfg| {
                cfg.ui = ui;
                Ok(())
            })
            .unwrap();
            assert_eq!(home.load().unwrap().ui, ui);
        }
    }
}
