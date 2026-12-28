use serde_json::{Value, json};

use super::{AcpClient, ProtoError};

/// The configuration snapshot returned by the peer, not Ion model metadata.
#[derive(Debug)]
pub struct PeerSession {
    pub id: String,
    pub config_options: Vec<Value>,
}

/// Opaque identifiers for `session/set_config_option`, including grouped choices.
#[derive(Debug)]
pub struct ModelSelect<'a> {
    pub id: &'a str,
    pub current: Option<&'a str>,
    pub choices: Vec<(&'a str, &'a str)>,
}

impl PeerSession {
    /// Prefer the protocol category; older peers only set the conventional ID.
    pub fn model_select(&self) -> Result<Option<ModelSelect<'_>>, ProtoError> {
        let mut models = self
            .config_options
            .iter()
            .filter(|opt| opt["category"] == "model");
        let id = match (models.next(), models.next()) {
            (None, _) if !self.config_options.iter().any(|o| o["id"] == "model") => {
                return Ok(None);
            }
            (None, _) => "model",
            (Some(opt), None) => opt["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| ProtoError::Protocol("missing model option ID".into()))?,
            _ => return Err(ProtoError::Protocol("ambiguous model options".into())),
        };
        let option = self.option(id)?;
        let choices = entries(option)
            .map(|entry| {
                let value = entry["value"]
                    .as_str()
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| ProtoError::Protocol("invalid model choice".into()))?;
                Ok((value, entry["name"].as_str().unwrap_or(value)))
            })
            .collect::<Result<_, ProtoError>>()?;
        Ok(Some(ModelSelect {
            id,
            current: option["currentValue"].as_str(),
            choices,
        }))
    }

    /// Return only unambiguous effort labels, retaining the peer's opaque option
    /// and value IDs. The model selection can replace this entire select.
    pub fn effort_option(&self) -> Option<(&str, &str)> {
        let mut choices = self.config_options.iter().filter(|opt| {
            opt["type"] == "select"
                && ["category", "id"].iter().any(|key| {
                    matches!(
                        opt[*key].as_str(),
                        Some("thought_level" | "reasoning_effort" | "effort")
                    )
                })
        });
        let option = choices.next()?;
        if choices.next().is_some() {
            return None;
        }
        Some((option["id"].as_str()?, option["currentValue"].as_str()?))
    }

    pub fn effort_value(&self, level: ion_agent::Effort) -> Option<&str> {
        let (id, current) = self.effort_option()?;
        let option = self.option(id).ok()?;
        // Some set_config_option acknowledgements contain only currentValue.
        // It is safe to reuse that value, not to infer other supported levels.
        if current.eq_ignore_ascii_case(level.label()) {
            return Some(current);
        }
        let mut matches = entries(option).filter_map(|entry| {
            let value = entry["value"].as_str()?;
            let label = ion_agent::Effort::levels()
                .find(|e| value.eq_ignore_ascii_case(e.label()))
                .map_or_else(|| entry["name"].as_str().unwrap_or(value), |e| e.label());
            label.eq_ignore_ascii_case(level.label()).then_some(value)
        });
        let value = matches.next()?;
        matches.next().is_none().then_some(value)
    }

    pub(super) fn open(id: String, mut result: Value) -> Result<Self, ProtoError> {
        let config_options = match result.get_mut("configOptions").map(Value::take) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(options)) => options,
            _ => return Err(ProtoError::Protocol("expected configOptions array".into())),
        };
        Ok(Self { id, config_options })
    }

    fn option(&self, id: &str) -> Result<&Value, ProtoError> {
        let mut matches = self.config_options.iter().filter(|opt| opt["id"] == id);
        match (matches.next(), matches.next()) {
            (Some(opt), None) if opt["type"] == "select" => Ok(opt),
            _ => Err(ProtoError::Protocol(format!(
                "peer did not advertise a unique select option {id:?}; check --list-options"
            ))),
        }
    }
}

fn entries(option: &Value) -> impl Iterator<Item = &Value> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| {
            entry["options"]
                .as_array()
                .map_or(std::slice::from_ref(entry), Vec::as_slice)
        })
}

impl AcpClient {
    /// Apply opaque peer IDs in order. Each response replaces the entire set:
    /// switching models can change both the available levels and their IDs.
    pub async fn configure(
        &self,
        session: &mut PeerSession,
        selections: &[(String, String)],
    ) -> Result<(), ProtoError> {
        let mut ids = std::collections::HashSet::new();
        if selections.iter().any(|(key, _)| !ids.insert(key)) {
            return Err(ProtoError::InvalidRequest("duplicate ACP option"));
        }
        for (i, (id, value)) in selections.iter().enumerate() {
            let option = session.option(id)?;
            // Some peers confirm the new selection with only currentValue.
            // Reusing it needs no write; a change still needs an offered ID.
            if option["currentValue"] != value.as_str()
                && !entries(option).any(|entry| entry["value"] == *value)
            {
                return Err(ProtoError::Protocol(format!(
                    "peer does not offer {value:?} for {id:?}; check --list-options"
                )));
            }
            if option["currentValue"] != value.as_str() {
                let method = "session/set_config_option";
                let params = json!({"sessionId": session.id, "configId": id, "value": value});
                let result = tokio::time::timeout(self.cfg.request_timeout, async {
                    self.call(method, &params, Some((&session.id, false)))
                        .await?
                        .wait(|_| {})
                        .await
                })
                .await
                .map_err(|_| ProtoError::Timeout(method))??;
                *session = PeerSession::open(session.id.clone(), result)?;
            }
            for (key, expected) in &selections[..=i] {
                if session.option(key)?["currentValue"] != expected.as_str() {
                    return Err(ProtoError::Protocol(format!(
                        "peer did not confirm requested value for {key:?}"
                    )));
                }
            }
        }
        Ok(())
    }
}
