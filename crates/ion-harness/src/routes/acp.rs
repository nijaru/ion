use std::{borrow::Cow, collections::BTreeMap};

use ion_ai::{Effort, ModelId, ModelRef, ProviderId};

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
    literal: bool,
    levels: Vec<Effort>,
}

#[derive(Debug, Clone, Copy)]
pub struct AcpRoute<'a> {
    pub provider: &'a AcpProvider,
    pub model: &'a str,
    pub name: &'a str,
    /// Commands don't supply a config ID. Resolve it from the live session.
    pub model_option: Option<&'a str>,
    pub enabled_efforts: &'a [Effort],
    literal: bool,
}

impl<'a> AcpRoute<'a> {
    pub fn model_ref(&self) -> ModelRef {
        ModelRef {
            provider: ProviderId(self.provider.id.clone()),
            model: ModelId(self.model.to_owned()),
        }
    }

    /// Never send a synthetic family name or guess an unsupported level.
    pub fn peer_value(&self, effort: Option<Effort>) -> Option<Cow<'a, str>> {
        match effort {
            None if self.literal => Some(Cow::Borrowed(self.model)),
            Some(level) if self.enabled_efforts.contains(&level) => {
                if self.provider.id == ANTIGRAVITY {
                    Some(Cow::Owned(format!("{}-{}", self.model, level.label())))
                } else {
                    Some(Cow::Borrowed(self.model))
                }
            }
            _ => None,
        }
    }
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
                    literal: false,
                    levels: Vec::new(),
                });
                model.levels.push(level);
            } else {
                let model = models.entry(id.clone()).or_default();
                model.literal = true;
                model.name.clone_from(name);
            }
        }
        for model in models.values_mut() {
            model.levels = Effort::levels()
                .filter(|e| model.levels.contains(e))
                .collect();
        }
        Some(Self {
            provider,
            option,
            models,
        })
    }

    /// A separate select does not change the model ID on generic peers.
    pub fn with_efforts(mut self, levels: &[Effort]) -> Self {
        if self.provider.id != ANTIGRAVITY {
            for model in self.models.values_mut() {
                model.levels = Effort::levels().filter(|e| levels.contains(e)).collect();
            }
        }
        self
    }

    pub fn routes(&self) -> impl Iterator<Item = AcpRoute<'_>> {
        self.models.iter().map(|(model, data)| AcpRoute {
            provider: &self.provider,
            model,
            name: &data.name,
            model_option: self.option.as_deref(),
            enabled_efforts: &data.levels,
            literal: data.literal,
        })
    }
}
