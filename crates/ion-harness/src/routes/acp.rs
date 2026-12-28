use std::collections::BTreeMap;

use ion_ai::Effort;

use crate::config::{ANTIGRAVITY, AcpProvider};

/// Discovery metadata only. A peer is not an HTTP `Route` or an executable
/// `ModelBinding`; the session host must bind the peer and confirm its selection.
#[derive(Debug)]
pub struct AcpCatalog {
    pub provider: AcpProvider,
    option: Option<String>,
    models: BTreeMap<String, Model>,
}

#[derive(Debug, Default)]
struct Model {
    name: String,
    levels: Option<Vec<Effort>>,
}

#[derive(Debug, Clone, Copy)]
pub struct AcpRoute<'a> {
    pub provider: &'a AcpProvider,
    pub model: &'a str,
    pub name: &'a str,
    /// Commands don't supply a config ID. Resolve it from the live session.
    pub model_option: Option<&'a str>,
    /// None means unprobed; an empty slice means no supported levels.
    pub enabled_efforts: Option<&'a [Effort]>,
}

fn valid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 1024 && s.trim() == s && !s.chars().any(char::is_control)
}

fn agy_variant(id: &str) -> Option<(&str, Effort)> {
    let (base, suffix) = id.rsplit_once('-')?;
    let level = Effort::levels().find(|e| e.label() == suffix)?;
    valid(base).then_some((base, level))
}

fn family_name(name: &str, effort: Effort) -> &str {
    if let Some((family, suffix)) = name.strip_suffix(')').and_then(|s| s.rsplit_once(" ("))
        && !family.is_empty()
        && suffix.eq_ignore_ascii_case(effort.label())
    {
        return family;
    }
    name
}

impl AcpCatalog {
    pub fn empty(provider: AcpProvider) -> Self {
        Self {
            provider,
            option: None,
            models: BTreeMap::new(),
        }
    }

    /// Only the Antigravity preset assigns meaning to a model ID suffix.
    /// Keep generic select values opaque, even when they look like effort levels.
    pub fn new(
        provider: AcpProvider,
        option: Option<String>,
        choices: &[(String, String)],
    ) -> Option<Self> {
        if option.as_deref().is_some_and(|id| !valid(id)) {
            return None;
        }
        let mut models = BTreeMap::new();
        for (id, name) in choices {
            if !valid(id) || !valid(name) {
                return None;
            }
            if provider.id == ANTIGRAVITY
                && let Some((base, level)) = agy_variant(id)
            {
                let model = models.entry(base.to_owned()).or_insert_with(|| Model {
                    name: family_name(name, level).into(),
                    levels: None,
                });
                model.levels.get_or_insert_default().push(level);
            } else {
                let model = models.entry(id.clone()).or_default();
                model.name.clone_from(name);
            }
        }
        for levels in models.values_mut().filter_map(|m| m.levels.as_mut()) {
            *levels = Effort::levels().filter(|e| levels.contains(e)).collect();
        }
        Some(Self {
            provider,
            option,
            models,
        })
    }

    /// A separate effort select describes only the current literal model.
    pub fn with_efforts(mut self, current: &str, levels: &[Effort]) -> Self {
        if let Some(model) = self.models.get_mut(current) {
            model
                .levels
                .get_or_insert_with(|| Effort::levels().filter(|e| levels.contains(e)).collect());
        }
        self
    }

    pub fn routes(&self) -> impl Iterator<Item = AcpRoute<'_>> {
        self.models.iter().map(|(model, data)| AcpRoute {
            provider: &self.provider,
            model,
            name: &data.name,
            model_option: self.option.as_deref(),
            enabled_efforts: data.levels.as_deref(),
        })
    }
}
