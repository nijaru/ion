use std::io::Write;

use ion_ai::http::WireFormat;
use ion_harness::{
    auth::{AuthStore, valid_provider_id},
    config::{Config, IonHome, PROVIDERS, Route},
};
use tokio::io::{AsyncBufRead, BufReader};

use super::input::{self, Line};
use crate::setup::input as invalid;

pub async fn add_provider(home: &IonHome) -> crate::Result<String> {
    let mut src = BufReader::new(ion::proto::stdio::stdin()?);
    run(home, &mut src, &mut std::io::stdout()).await
}

struct Prompt<'a, R, W> {
    src: &'a mut R,
    out: &'a mut W,
}

impl<R: AsyncBufRead + Unpin, W: Write> Prompt<'_, R, W> {
    fn say(&mut self, text: &str) -> crate::Result<()> {
        writeln!(self.out, "{text}")?;
        Ok(self.out.flush()?)
    }

    async fn line(&mut self, prompt: &str) -> crate::Result<String> {
        write!(self.out, "{prompt}")?;
        self.out.flush()?;
        match input::line(&mut *self.src, false).await? {
            Line::Text(buf) => {
                Ok(String::from_utf8(buf).map_err(|_| invalid("Input must be valid UTF-8"))?)
            }
            Line::End => Err(canceled().into()),
            Line::Overflow => {
                Err(invalid(format!("Input exceeds {} KiB", input::LIMIT / 1024)).into())
            }
        }
    }

    async fn fill(
        &mut self,
        prompt: &str,
        route: &mut Route,
        mut parse: impl FnMut(&mut Route, &str) -> Result<(), String>,
    ) -> crate::Result<()> {
        loop {
            let raw = self.line(prompt).await?;
            let mut next = route.clone();
            match parse(&mut next, raw.trim()) {
                Ok(()) => {
                    *route = next;
                    return Ok(());
                }
                Err(msg) => self.say(&msg)?,
            }
        }
    }
}

async fn run<R: AsyncBufRead + Unpin, W: Write>(
    home: &IonHome,
    src: &mut R,
    out: &mut W,
) -> crate::Result<String> {
    let mut ui = Prompt { src, out };
    ui.say("Create a custom provider. No API key is requested here; use /login after saving.")?;
    let cfg = home.load()?;
    let keys = AuthStore::new(home.clone()).saved_api_keys()?;
    let mut route = Route {
        provider: String::new(),
        model: "model".into(),
        wire: WireFormat::ChatCompletions,
        endpoint: String::new(),
        api_key_env: None,
        chat_token_field: None,
        context_window: None,
        reported_context_window: None,
        pricing: None,
        default_effort: None,
    };
    ui.fill("Provider name: ", &mut route, |r, raw| {
        check_name(&cfg, &keys, raw)?;
        r.provider = raw.into();
        Ok(())
    })
    .await?;
    ui.fill("Endpoint URL (no credentials): ", &mut route, |r, raw| {
        r.endpoint = raw.into();
        check_route(r)
    })
    .await?;
    ui.fill(
        "Wire format [chat] (chat, responses, anthropic, gemini): ",
        &mut route,
        |r, raw| {
            r.wire = parse_wire(raw)?;
            Ok(())
        },
    )
    .await?;
    ui.fill(
        "API key env var (optional; leave blank to use /login): ",
        &mut route,
        |r, raw| {
            r.api_key_env = (!raw.is_empty()).then(|| raw.to_owned());
            check_route(r)
        },
    )
    .await?;
    ui.fill("Model ID: ", &mut route, |r, raw| {
        r.model = raw.into();
        check_route(r)
    })
    .await?;
    ui.fill(
        "Context window in tokens (optional): ",
        &mut route,
        |r, raw| {
            r.context_window = parse_window(raw)?;
            check_route(r)
        },
    )
    .await?;

    let wire = serde_json::to_value(route.wire)?;
    let wire = wire.as_str().unwrap_or_default();
    let mut summary = format!(
        "Provider: {}\nEndpoint: {}\nWire: {wire}\nModel: {}",
        route.provider, route.endpoint, route.model
    );
    if let Some(env) = &route.api_key_env {
        summary.push_str(&format!("\nAPI key env: {env}"));
    }
    if let Some(window) = route.context_window {
        summary.push_str(&format!("\nContext window: {window}"));
    }
    ui.say(&summary)?;
    let name = route.provider.clone();
    loop {
        let raw = ui.line(&format!("Save provider {name}? [Y/n]: ")).await?;
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "y" | "yes" => break,
            "n" | "no" => return Err(canceled().into()),
            _ => ui.say("Answer y or n.")?,
        }
    }

    home.update_config(|cfg| -> crate::Result<()> {
        let keys = AuthStore::new(home.clone()).saved_api_keys()?;
        check_name(cfg, &keys, &name).map_err(invalid)?;
        cfg.update_route(route);
        Ok(())
    })?;
    Ok(name)
}

fn canceled() -> std::io::Error {
    invalid("Provider creation canceled")
}

fn check_name(cfg: &Config, keys: &[String], id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("Enter a provider name.".into());
    }
    if !valid_provider_id(id) {
        return Err("Use only letters, digits, _ and - in the provider name.".into());
    }
    if PROVIDERS.iter().any(|p| p.id.eq_ignore_ascii_case(id)) {
        return Err(format!("{id} is a built-in provider; choose a new name."));
    }
    if cfg
        .active
        .iter()
        .chain(&cfg.routes)
        .any(|r| r.provider.eq_ignore_ascii_case(id))
    {
        return Err(format!(
            "Provider {id} already exists in config.json; choose a new name."
        ));
    }
    if keys.iter().any(|key| key.eq_ignore_ascii_case(id)) {
        return Err(format!(
            "Provider {id} already has a saved credential; run /logout {id} first or choose a new name."
        ));
    }
    Ok(())
}

fn parse_wire(raw: &str) -> Result<WireFormat, String> {
    match raw.to_ascii_lowercase().as_str() {
        "" | "chat" => Ok(WireFormat::ChatCompletions),
        "responses" => Ok(WireFormat::Responses),
        "anthropic" => Ok(WireFormat::Anthropic),
        "gemini" => Ok(WireFormat::Gemini),
        "codex" => Err("Codex wire format is reserved for openai-codex.".into()),
        _ => Err("Choose chat, responses, anthropic, or gemini.".into()),
    }
}

fn parse_window(raw: &str) -> Result<Option<u64>, String> {
    match raw.parse::<u64>() {
        Ok(n) if n > 0 => Ok(Some(n)),
        _ if raw.is_empty() => Ok(None),
        _ => Err("Context window must be a positive whole number, or leave blank.".into()),
    }
}

fn check_route(route: &Route) -> Result<(), String> {
    route.validate().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use ion_harness::config::{ConfigError, UiSettings};

    use super::*;

    fn home() -> (tempfile::TempDir, IonHome) {
        let dir = tempfile::tempdir().unwrap();
        let home = IonHome::new(dir.path().join("ion"));
        (dir, home)
    }

    async fn drive(home: &IonHome, input: &str) -> (crate::Result<String>, String) {
        let mut src = BufReader::new(input.as_bytes());
        let mut out = Vec::new();
        let result = run(home, &mut src, &mut out).await;
        (result, String::from_utf8(out).unwrap())
    }

    fn route(provider: &str, model: &str) -> Route {
        let mut route = PROVIDERS[0].route(model);
        route.provider = provider.into();
        route
    }

    #[tokio::test]
    async fn adds_chat_provider_without_activating_or_overwriting_config() {
        let (_dir, home) = home();
        let before = route("existing", "first");
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.active = Some(before.clone());
            cfg.routes = vec![before.clone()];
            cfg.ui = UiSettings {
                show_tokens: true,
                ..UiSettings::default()
            };
            Ok(())
        })
        .unwrap();
        let (result, output) = drive(
            &home,
            "acme\nhttps://api.acme.test/v1\n\n\nacme-model\n128000\ny\n",
        )
        .await;
        assert_eq!(result.unwrap(), "acme");
        assert!(output.contains("use /login after saving"));
        let cfg = home.load().unwrap();
        assert_eq!(cfg.active.as_ref(), Some(&before));
        assert_eq!(cfg.routes[0], before);
        let added = &cfg.routes[1];
        assert_eq!(added.provider, "acme");
        assert_eq!(added.endpoint, "https://api.acme.test/v1");
        assert_eq!(added.wire, WireFormat::ChatCompletions);
        assert_eq!(added.model, "acme-model");
        assert_eq!(added.context_window, Some(128_000));
        assert_eq!(added.chat_token_field, None);
        assert!(cfg.ui.show_tokens);
    }

    #[tokio::test]
    async fn validates_names_endpoint_wire_env_model_and_context() {
        let (_dir, home) = home();
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.routes = vec![route("taken", "m")];
            Ok(())
        })
        .unwrap();
        let store = AuthStore::new(home.clone());
        store
            .save_api_key("orphan", "orphan-fixture-key".into())
            .await
            .unwrap();
        let input = concat!(
            "openai\ntaken\norphan\nbad name\nacme\n",
            "http://user:pass@example.test/v1\nhttps://example.test/v1?key=secret\n",
            "https://example.test/v1\n",
            "codex\nnope\nchat\n",
            "OPENAI_API_KEY\n1BAD\nACME_KEY\n",
            "\nbad\tmodel\nacme-model\n",
            "0\n\nmaybe\ny\n",
        );
        let (result, output) = drive(&home, input).await;
        assert_eq!(result.unwrap(), "acme");
        for msg in [
            "built-in provider",
            "already exists in config.json",
            "already has a saved credential",
            "Use only letters, digits, _ and -",
            "userinfo",
            "cannot contain a query or fragment",
            "reserved for openai-codex",
            "Choose chat, responses, anthropic, or gemini.",
            "reserved for their built-in providers",
            "invalid API key environment variable name",
            "invalid model ID",
            "positive whole number",
            "Answer y or n.",
        ] {
            assert!(output.contains(msg), "{msg}");
        }
        let cfg = home.load().unwrap();
        let added = &cfg.routes[1];
        assert_eq!(added.provider, "acme");
        assert_eq!(added.api_key_env.as_deref(), Some("ACME_KEY"));
        assert_eq!(added.model, "acme-model");
        assert_eq!(added.context_window, None);
        assert_eq!(
            store.api_key("orphan").unwrap().as_deref(),
            Some("orphan-fixture-key")
        );
        assert!(store.api_key("fresh").unwrap().is_none());
    }

    #[tokio::test]
    async fn cancellation_and_bounds_leave_files_unchanged() {
        let (_dir, home) = home();
        let before = route("existing", "first");
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.active = Some(before);
            Ok(())
        })
        .unwrap();
        AuthStore::new(home.clone())
            .save_api_key("other", "other-fixture-key".into())
            .await
            .unwrap();
        let config = std::fs::read(home.path().join("config.json")).unwrap();
        let auth = std::fs::read(home.path().join("auth.json")).unwrap();

        for input in ["acme\n", "acme\nhttps://example.test/v1\n\n\nmodel\n\nn\n"] {
            let (result, _) = drive(&home, input).await;
            assert!(result.unwrap_err().to_string().contains("canceled"));
            assert_eq!(
                std::fs::read(home.path().join("config.json")).unwrap(),
                config
            );
            assert_eq!(std::fs::read(home.path().join("auth.json")).unwrap(), auth);
        }
        let long = "x".repeat(input::LIMIT + 1);
        let (result, _) = drive(&home, &format!("{long}\n")).await;
        assert!(result.unwrap_err().to_string().contains("exceeds 8 KiB"));
        let mut src = BufReader::new([b'a', 0xff, b'\n'].as_slice());
        let mut out = Vec::new();
        let result = run(&home, &mut src, &mut out).await;
        assert!(result.unwrap_err().to_string().contains("valid UTF-8"));
        assert_eq!(
            std::fs::read(home.path().join("config.json")).unwrap(),
            config
        );
        assert_eq!(std::fs::read(home.path().join("auth.json")).unwrap(), auth);
    }

    #[test]
    fn parses_supported_wire_names() {
        assert_eq!(parse_wire("").unwrap(), WireFormat::ChatCompletions);
        assert_eq!(parse_wire("responses").unwrap(), WireFormat::Responses);
        assert_eq!(parse_wire("Anthropic").unwrap(), WireFormat::Anthropic);
        assert_eq!(parse_wire("gemini").unwrap(), WireFormat::Gemini);
        assert!(parse_wire("codex").unwrap_err().contains("reserved"));
    }
}
