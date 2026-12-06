#![allow(clippy::unwrap_used)]

use ion_coding::config::{Config, ConfigError, IonHome, Pricing, Provider, Route, UiSettings};

#[test]
fn route_metadata_round_trips_and_overrides_cloud_defaults() {
    let mut route = Provider::find("openai").unwrap().route("gpt-5-mini");
    assert_eq!(route.effective_context_window(), Some(400_000));
    assert_eq!(route.effective_pricing().unwrap().input, 0.25);
    let mut json = serde_json::to_value(&route).unwrap();
    assert!(json.get("context_window").is_none());
    assert!(json.get("pricing").is_none());
    json["context_window"] = 262_144.into();
    json["pricing"] = serde_json::json!({"input": 1.5, "output": 2.0});
    route = serde_json::from_value(json).unwrap();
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
        cfg.active = Some(route.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(home.load().unwrap().active, Some(route));

    for (provider, model, win) in [
        ("anthropic", "claude-sonnet-4-5", 200_000),
        ("google", "models/gemini-2.5-pro", 1_048_576),
        ("openai", "o4-mini", 200_000),
    ] {
        let r = Provider::find(provider).unwrap().route(model);
        assert_eq!(r.effective_context_window(), Some(win));
        assert!(r.effective_pricing().is_some());
    }
    let local: Route = serde_json::from_value(serde_json::json!({
        "provider": "local", "model": "gpt-5-mini", "wire": "chat", "endpoint": "http://127.0.0.1:8000/v1"
    })).unwrap();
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

#[test]
fn ui_settings_default_each_field_and_round_trip_through_config_json() {
    for (json, group_tools, inline_diffs, show_tokens, show_cache_hit) in [
        ("{}", true, true, false, false),
        (r#"{"ui":{}}"#, true, true, false, false),
        (r#"{"ui":{"group_tools":false}}"#, false, true, false, false),
        (
            r#"{"ui":{"inline_diffs":false}}"#,
            true,
            false,
            false,
            false,
        ),
        (r#"{"ui":{"show_tokens":true}}"#, true, true, true, false),
        (r#"{"ui":{"show_cache_hit":true}}"#, true, true, false, true),
    ] {
        let cfg: Config = serde_json::from_str(json).unwrap();
        assert_eq!(
            cfg.ui,
            UiSettings {
                group_tools,
                inline_diffs,
                show_tokens,
                show_cache_hit,
                show_thinking: false,
            }
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let home = IonHome::new(dir.path().join("ion"));
    for group_tools in [true, false] {
        for inline_diffs in [true, false] {
            let ui = UiSettings {
                group_tools,
                inline_diffs,
                show_tokens: !group_tools,
                show_cache_hit: !inline_diffs,
                show_thinking: !group_tools,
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
