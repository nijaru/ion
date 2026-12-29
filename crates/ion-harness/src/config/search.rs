//! Ordered search authority. A product is never inferred from an API key.
use serde::{Deserialize, Serialize};

macro_rules! products {
    ($($name:ident => $id:literal, $label:literal;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
        pub enum SearchProvider { $(#[serde(rename=$id)] $name,)+ }
        impl<'de> Deserialize<'de> for SearchProvider {
            fn deserialize<D:serde::Deserializer<'de>>(de:D)->Result<Self,D::Error>{
                match String::deserialize(de)?.as_str() {
                    $($id => Ok(Self::$name),)+
                    _=>Err(serde::de::Error::custom("unknown search product; use e.g. parallel/fast or exa/lite")),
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
    DeepSeek => "deepseek", "DeepSeek";
    Firecrawl => "firecrawl", "Firecrawl";
    X => "x", "X";
    Codex => "openai-codex", "OpenAI Codex";
    OpenAi => "openai", "OpenAI";
    Anthropic => "anthropic", "Anthropic";
    Gemini => "gemini", "Gemini";
    Meta => "meta", "Meta";
    OpenRouter => "openrouter", "OpenRouter";
    Xai => "xai", "xAI";
    XaiX => "xai-x", "xAI X";
    Cloudflare => "cloudflare", "Cloudflare";
}

impl SearchProvider {
    pub fn default_key(self) -> Option<&'static str> {
        use SearchProvider::*;
        Some(match self {
            ParallelTurbo | ParallelFast | ParallelBasic | ParallelAdvanced => "PARALLEL_API_KEY",
            ExaAuto | ExaLite => "EXA_API_KEY",
            Brave => "BRAVE_API_KEY",
            DeepSeek => "DEEPSEEK_API_KEY",
            X => "X_API_BEARER_TOKEN",
            _ => return None,
        })
    }

    pub fn billing(self) -> &'static str {
        match self {
            Self::Firecrawl => "keyless",
            Self::Native => "subscription or metered",
            Self::Codex => "subscription",
            Self::Cloudflare => "metered gateway",
            _ => "metered",
        }
    }

    pub(crate) fn batch(self) -> bool {
        matches!(
            self,
            Self::ParallelTurbo | Self::ParallelFast | Self::ParallelBasic | Self::ParallelAdvanced
        )
    }
}

// Provider-specific account names only. An arbitrary environment reference
// could send an unrelated service's credential to a search endpoint.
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
    pub fn credential(&self) -> Option<&str> {
        self.credential.as_deref().or(self.provider.default_key())
    }
    pub fn availability(&self) -> &'static str {
        match self.credential() {
            Some(name) if std::env::var(name).is_ok_and(|v| !v.trim().is_empty()) => {
                "credential set"
            }
            Some(_) => "missing credential",
            None if self.provider == SearchProvider::Firecrawl => "available",
            None => "adapter unavailable",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "Self", deny_unknown_fields)]
struct Account {
    provider: SearchProvider,
    credential: String,
}
crate::object::config_object!(Account);

#[derive(Deserialize)]
#[serde(untagged)]
enum Entry {
    Id(SearchProvider),
    Account(Account),
}

impl<'de> Deserialize<'de> for SearchRoute {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        match Entry::deserialize(de)? {
            Entry::Id(provider) => Ok(Self::new(provider)),
            Entry::Account(Account {
                provider,
                credential,
            }) => {
                let Some(default) = provider.default_key() else {
                    return Err(serde::de::Error::custom(
                        "this search provider does not accept a credential",
                    ));
                };
                if !search_key(&credential)
                    || credential.split('_').next() != default.split('_').next()
                {
                    return Err(serde::de::Error::custom(
                        "expected a provider-specific search credential name",
                    ));
                }
                Ok(Self {
                    provider,
                    credential: (credential != default).then_some(credential),
                })
            }
        }
    }
}
impl Serialize for SearchRoute {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match &self.credential {
            None => self.provider.serialize(s),
            Some(key) => Account {
                provider: self.provider,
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
    SearchSettings::new(Vec::deserialize(de)?)
        .map(|s| s.providers)
        .map_err(serde::de::Error::custom)
}

impl SearchSettings {
    pub fn new(providers: Vec<SearchRoute>) -> Result<Self, &'static str> {
        if providers.is_empty() {
            return Err("search.providers must be nonempty");
        }
        let mut seen = std::collections::HashSet::new();
        if providers.iter().any(|route| !seen.insert(route)) {
            return Err("duplicate search.providers route");
        }
        Ok(Self { providers })
    }
    pub fn providers(&self) -> &[SearchRoute] {
        &self.providers
    }
    pub fn chain(&self) -> String {
        self.providers
            .iter()
            .map(|r| r.provider.label())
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
    fn strict_ordered_routes() {
        assert_eq!(
            serde_json::to_value(SearchSettings::default()).unwrap(),
            json!({"providers":["native"]})
        );
        let routes = json!({"providers":["native","parallel/fast","exa/lite",{"provider":"exa/lite","credential":"EXA_WORK_API_KEY"},"x"]});
        let settings: SearchSettings = serde_json::from_value(routes.clone()).unwrap();
        assert_eq!(serde_json::to_value(settings).unwrap(), routes);
        for bad in [
            r#"[]"#,
            r#"{"enabled":true}"#,
            r#"{"providers":[]}"#,
            r#"{"providers":["exa"]}"#,
            r#"{"providers":["parallel"]}"#,
            r#"{"providers":["other"]}"#,
            r#"{"providers":["native","native"]}"#,
            r#"{"providers":[{"native":null}]}"#,
            r#"{"providers":[{"provider":"x"}]}"#,
            r#"{"providers":["native"],"providers":["firecrawl"]}"#,
            r#"{"providers":["brave",{"provider":"brave","credential":"BRAVE_API_KEY"}]}"#,
            r#"{"providers":[{"provider":"exa/auto","credential":"EXA_API_KEY","foo":1}]}"#,
            r#"{"providers":[{"provider":"exa/auto","provider":"exa/lite","credential":"EXA_API_KEY"}]}"#,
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
