//! Ordered search authority. A product is never inferred from an API key.
use serde::{Deserialize, Serialize};

macro_rules! products {
    ($($name:ident => $id:literal, $label:literal;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub enum SearchProvider { $(#[serde(rename=$id)] $name,)+ }
        impl TryFrom<String> for SearchProvider {
            type Error = &'static str;
            fn try_from(id: String) -> Result<Self, Self::Error> {
                match id.as_str() {
                    $($id => Ok(Self::$name),)+
                    "parallel" => Ok(Self::ParallelFast),
                    "exa" => Ok(Self::ExaLite),
                    _ => Err("unknown search product; use e.g. parallel/fast or exa/lite"),
                }
            }
        }
        impl SearchProvider {
            pub const ALL: &'static [Self] = &[$(Self::$name,)+];
            pub fn id(self) -> &'static str { match self { $(Self::$name => $id,)+ } }
            pub fn label(self) -> &'static str { match self { $(Self::$name => $label,)+ } }
        }
    }
}
products! {
    Native => "native", "Native";
    ParallelTurbo => "parallel/turbo", "Parallel Turbo";
    ParallelFast => "parallel/fast", "Parallel Fast";
    ParallelBasic => "parallel/basic", "Parallel Basic";
    ParallelAdvanced => "parallel/advanced", "Parallel Advanced";
    ExaLite => "exa/lite", "Exa Lite";
    ExaAuto => "exa/auto", "Exa Auto";
    Brave => "brave", "Brave";
    Firecrawl => "firecrawl", "Firecrawl";
    Codex => "openai-codex", "OpenAI Codex";
    OpenAi => "openai", "OpenAI";
    Anthropic => "anthropic", "Anthropic";
    Gemini => "gemini", "Gemini";
    DeepSeek => "deepseek", "DeepSeek";
    OpenRouter => "openrouter", "OpenRouter";
}

impl SearchProvider {
    pub fn default_key(self) -> Option<&'static str> {
        use SearchProvider::*;
        Some(match self {
            ParallelTurbo | ParallelFast | ParallelBasic | ParallelAdvanced => "PARALLEL_API_KEY",
            ExaLite | ExaAuto => "EXA_API_KEY",
            Brave => "BRAVE_API_KEY",
            DeepSeek => "DEEPSEEK_API_KEY",
            _ => return None,
        })
    }

    pub fn billing(self) -> &'static str {
        match self {
            Self::Firecrawl => "keyless",
            Self::Native => "subscription or metered",
            Self::Codex => "subscription",
            _ => "metered",
        }
    }
}

// Keep scrubbing older provider variables from child processes, even for
// products we no longer offer. Route overrides also require a matching prefix.
pub(crate) fn search_key(name: &str) -> bool {
    let Some((prefix, rest)) = name.split_once('_') else {
        return false;
    };
    let suffix = match prefix {
        "BRAVE" | "PARALLEL" | "DEEPSEEK" | "EXA" => "API_KEY",
        "X" => "API_BEARER_TOKEN",
        _ => return false,
    };
    rest == suffix
        || rest
            .strip_suffix(suffix)
            .and_then(|s| s.strip_suffix('_'))
            .is_some_and(|s| {
                s.split('_').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                })
            })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(try_from = "Entry")]
pub struct SearchRoute {
    provider: SearchProvider,
    credential: Option<String>,
}

impl SearchRoute {
    pub fn new(provider: SearchProvider) -> Self {
        Self {
            provider,
            credential: None,
        }
    }
    pub fn provider(&self) -> SearchProvider {
        self.provider
    }
    pub fn label(&self) -> String {
        let label = self.provider.label();
        match &self.credential {
            Some(name) => format!("{label} [{name}]"),
            None => label.into(),
        }
    }
    pub fn credential(&self) -> Option<&str> {
        self.credential.as_deref().or(self.provider.default_key())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "Self", deny_unknown_fields)]
struct Account {
    provider: String,
    credential: String,
}
crate::object::config_object!(Account);

#[derive(Deserialize)]
#[serde(untagged)]
enum Entry {
    Id(String),
    Account(Account),
    Invalid(serde::de::IgnoredAny),
}

// Validate after matching the shape: untagged deserialization otherwise erases
// the product error. Never include a rejected ID or credential in diagnostics.
impl TryFrom<Entry> for SearchRoute {
    type Error = &'static str;

    fn try_from(entry: Entry) -> Result<Self, Self::Error> {
        let account = match entry {
            Entry::Id(id) => return Ok(Self::new(id.try_into()?)),
            Entry::Account(account) => account,
            Entry::Invalid(_) => {
                return Err(
                    "expected a search product ID or an object with provider and credential strings",
                );
            }
        };
        let provider = SearchProvider::try_from(account.provider)?;
        let credential = account.credential;
        let default = provider
            .default_key()
            .ok_or("this search provider does not accept a credential")?;
        if !search_key(&credential) || credential.split('_').next() != default.split('_').next() {
            return Err("expected a provider-specific search credential name");
        }
        Ok(Self {
            provider,
            credential: (credential != default).then_some(credential),
        })
    }
}
impl Serialize for SearchRoute {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match &self.credential {
            None => self.provider.serialize(s),
            Some(key) => Account {
                provider: self.provider.id().into(),
                credential: key.clone(),
            }
            .serialize(s),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self", deny_unknown_fields)]
pub struct SearchSettings {
    #[serde(deserialize_with = "providers")]
    providers: Vec<SearchRoute>,
}
crate::object::config_object!(SearchSettings);

fn providers<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Vec<SearchRoute>, D::Error> {
    let routes = Vec::<Entry>::deserialize(de)?
        .into_iter()
        .enumerate()
        .map(|(i, entry)| {
            SearchRoute::try_from(entry)
                .map_err(|err| serde::de::Error::custom(format!("search.providers[{i}]: {err}")))
        })
        .collect::<Result<_, D::Error>>()?;
    SearchSettings::new(routes)
        .map(|s| s.providers)
        .map_err(serde::de::Error::custom)
}

impl SearchSettings {
    pub fn new(providers: Vec<SearchRoute>) -> Result<Self, String> {
        if providers.is_empty() {
            return Err("search.providers must be nonempty".into());
        }
        let mut seen = std::collections::HashSet::new();
        if let Some(i) = providers
            .iter()
            .position(|route| !seen.insert(route.provider()))
        {
            return Err(format!("search.providers[{i}]: duplicate search route"));
        }
        Ok(Self { providers })
    }
    pub fn providers(&self) -> &[SearchRoute] {
        &self.providers
    }
    pub fn chain(&self) -> String {
        self.providers
            .iter()
            .map(SearchRoute::label)
            .collect::<Vec<_>>()
            .join(" → ")
    }
}
impl Default for SearchSettings {
    fn default() -> Self {
        Self {
            providers: vec![SearchRoute::new(SearchProvider::Native)],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_str, json};
    #[test]
    fn route_errors_identify_the_index_and_category_without_repeating_input() {
        for (entry, category) in [
            (json!("xai"), "unknown search product"),
            (json!("xai-x"), "unknown search product"),
            (json!("cloudflare"), "unknown search product"),
            (json!("secret"), "unknown search product"),
            (
                json!({"provider":"other","credential":"secret"}),
                "unknown search product",
            ),
            (
                json!({"provider":"native","credential":"secret"}),
                "does not accept a credential",
            ),
            (
                json!({"provider":"exa/lite","credential":"secret"}),
                "provider-specific search credential name",
            ),
            (
                json!({"credential":"secret"}),
                "provider and credential strings",
            ),
            (json!("native"), "duplicate search route"),
        ] {
            let err =
                serde_json::from_value::<SearchSettings>(json!({"providers":["native",entry]}))
                    .unwrap_err()
                    .to_string();
            assert!(
                err.contains("search.providers[1]") && err.contains(category),
                "{err}"
            );
            assert!(!err.contains("secret"));
        }
    }

    #[test]
    fn strict_ordered_routes() {
        assert_eq!(
            serde_json::to_value(SearchSettings::default()).unwrap(),
            json!({"providers":["native"]})
        );
        let routes = json!({"providers":["native","parallel/turbo","parallel/fast","parallel/basic","parallel/advanced",
            {"provider":"exa/lite","credential":"EXA_WORK_API_KEY"},"exa/auto",{"provider":"brave","credential":"BRAVE_WORK_API_KEY"},
            "firecrawl","openai-codex","openai","anthropic","gemini","deepseek","openrouter"]});
        let settings: SearchSettings = serde_json::from_value(routes.clone()).unwrap();
        assert_eq!(serde_json::to_value(settings).unwrap(), routes);
        for id in ["x", "meta", "xai", "xai-x", "cloudflare"] {
            assert!(serde_json::from_value::<SearchSettings>(json!({"providers":[id]})).is_err());
        }
        let bare: SearchSettings = from_str(r#"{"providers":["parallel","exa"]}"#).unwrap();
        assert_eq!(
            serde_json::to_value(bare).unwrap(),
            json!({"providers":["parallel/fast","exa/lite"]})
        );
        for bad in [
            r#"[]"#,
            r#"{"enabled":true}"#,
            r#"{"providers":[]}"#,
            r#"{"providers":["exa","exa/lite"]}"#,
            r#"{"providers":["parallel","parallel/fast"]}"#,
            r#"{"providers":["other"]}"#,
            r#"{"providers":["native","native"]}"#,
            r#"{"providers":[{"native":null}]}"#,
            r#"{"providers":[{"provider":"x"}]}"#,
            r#"{"providers":["native"],"providers":["firecrawl"]}"#,
            r#"{"providers":["exa/lite",{"provider":"exa/lite","credential":"EXA_WORK_API_KEY"}]}"#,
            r#"{"providers":[{"provider":"parallel/fast","credential":"EXA_API_KEY"}]}"#,
            r#"{"providers":[{"provider":"exa/lite","credential":"EXA_API_KEY","foo":1}]}"#,
            r#"{"providers":[{"provider":"exa/lite","provider":"exa/lite","credential":"EXA_API_KEY"}]}"#,
            r#"{"providers":[{"provider":"native","credential":"BRAVE_API_KEY"}]}"#,
            r#"{"providers":[{"provider":"firecrawl","credential":"FIRECRAWL_API_KEY"}]}"#,
            r#"{"providers":[{"provider":"x","credential":"EXA_API_KEY"}]}"#,
            r#"{"providers":[{"provider":"x","credential":"X_SECRET"}]}"#,
            r#"{"providers":[["x","X_API_BEARER_TOKEN"]]}"#,
        ] {
            assert!(from_str::<SearchSettings>(bad).is_err(), "{bad}");
        }
    }
}
