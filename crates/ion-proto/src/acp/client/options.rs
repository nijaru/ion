use serde_json::{Value, json};

use super::{AcpClient, ProtoError};

/// The configuration snapshot returned by the peer, not Ion model metadata.
#[derive(Debug)]
pub struct PeerSession {
    pub id: String,
    pub config_options: Vec<Value>,
}

impl PeerSession {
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

fn offered(option: &Value, value: &str) -> bool {
    option["options"].as_array().is_some_and(|options| {
        options
            .iter()
            .any(|entry| match entry["options"].as_array() {
                Some(group) => group.iter().any(|item| item["value"] == value),
                None => entry["value"] == value,
            })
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
            if !offered(option, value) {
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
