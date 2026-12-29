use std::{env, io};

use ion_ai::Effort;
use serde::{Deserialize, Serialize};

use super::{Config, PROVIDERS, valid_provider_id};

pub const ANTIGRAVITY: &str = "antigravity";

/// An agent process, not a model API. Both commands are argv, never shell text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Entry")]
pub struct AcpProvider {
    pub id: String,
    pub command: Vec<String>,
    /// Without a listing command, discover the peer's model select via session/new.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_command: Option<Vec<String>>,
    /// Share Ion workspace tools with this trusted peer over loopback HTTP MCP.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tool_bridge: bool,
}

crate::object::deserialize_object!(Entry);

#[derive(Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
struct Entry {
    id: String,
    command: Option<Vec<String>>,
    models_command: Option<Vec<String>>,
    #[serde(default)]
    tool_bridge: bool,
}

impl TryFrom<Entry> for AcpProvider {
    type Error = String;

    fn try_from(entry: Entry) -> Result<Self, Self::Error> {
        let provider = if entry.id == ANTIGRAVITY {
            let program = entry
                .command
                .as_ref()
                .and_then(|argv| argv.first())
                .map_or("agy", String::as_str);
            let mut preset = Self::antigravity(program);
            preset.tool_bridge = entry.tool_bridge;
            if let Some(command) = entry.command {
                preset.command = command;
            }
            if entry.models_command.is_some() {
                preset.models_command = entry.models_command;
            }
            preset
        } else {
            Self {
                id: entry.id,
                command: entry.command.ok_or("missing ACP command")?,
                models_command: entry.models_command,
                tool_bridge: entry.tool_bridge,
            }
        };
        provider.validate()?;
        Ok(provider)
    }
}

impl AcpProvider {
    pub fn antigravity(program: &str) -> Self {
        Self {
            id: ANTIGRAVITY.into(),
            command: vec![program.into(), "acp".into()],
            models_command: Some(vec![program.into(), "models".into()]),
            tool_bridge: false,
        }
    }

    /// Opt-in setup only. Never offer a workspace binary via a relative PATH entry.
    pub fn detect_antigravity() -> Option<Self> {
        env::split_paths(&env::var_os("PATH")?)
            .filter(|dir| dir.is_absolute())
            .find_map(|dir| {
                let program = dir.join(format!("agy{}", env::consts::EXE_SUFFIX));
                let meta = program.metadata().ok()?;
                #[cfg(unix)]
                if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 == 0 {
                    return None;
                }
                meta.is_file()
                    .then_some(Self::antigravity(program.to_str()?))
            })
    }

    fn validate(&self) -> Result<(), String> {
        if self.id.eq_ignore_ascii_case("ion")
            || !valid_provider_id(&self.id)
            || PROVIDERS
                .iter()
                .any(|p| p.id.eq_ignore_ascii_case(&self.id))
        {
            return Err(format!("invalid or reserved ACP provider ID {:?}", self.id));
        }
        for argv in std::iter::once(&self.command).chain(&self.models_command) {
            if argv.first().is_none_or(|s| s.trim().is_empty())
                || argv.iter().any(|s| s.contains('\0'))
            {
                return Err(format!("{}: expected non-empty ACP command argv", self.id));
            }
        }
        Ok(())
    }
}

#[test]
#[allow(clippy::unwrap_used)]
fn bridge_is_opt_in_for_presets_and_custom_peers() {
    use serde_json::{from_value, json, to_value};
    for mut entry in [
        json!({"id":"antigravity"}),
        json!({"id":"lab","command":["lab"]}),
    ] {
        let peer: AcpProvider = from_value(entry.clone()).unwrap();
        assert!(!peer.tool_bridge);
        assert!(to_value(peer).unwrap().get("tool_bridge").is_none());
        entry["tool_bridge"] = json!(true);
        let peer: AcpProvider = from_value(entry).unwrap();
        assert!(peer.tool_bridge);
        assert_eq!(
            from_value::<AcpProvider>(to_value(&peer).unwrap()).unwrap(),
            peer
        );
    }
}

crate::object::config_object!(AcpPreference);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct AcpPreference {
    pub model: String,
    pub default_effort: Effort,
}

impl Config {
    pub(super) fn acp_id(&self, id: &str) -> bool {
        id.split_once('/').is_some_and(|(provider, model)| {
            !model.is_empty()
                && model.trim() == model
                && model.len() <= 1024
                && !model.chars().any(char::is_control)
                && self.acp.iter().any(|p| p.id == provider)
        })
    }

    pub fn acp_effort(&self, id: &str) -> Option<Effort> {
        self.acp_preferences
            .iter()
            .find(|p| p.model == id)
            .map(|p| p.default_effort)
    }

    pub fn set_acp_effort(&mut self, id: &str, effort: Option<Effort>) {
        self.acp_preferences.retain(|p| p.model != id);
        if let Some(default_effort) = effort {
            self.acp_preferences.push(AcpPreference {
                model: id.into(),
                default_effort,
            });
        }
    }

    /// Remove only preferences owned by this peer, preserving native routes and defaults.
    pub fn disable_acp(&mut self, id: &str) {
        let belongs = |key: &str| key.split_once('/').is_some_and(|(p, _)| p == id);
        self.acp.retain(|peer| peer.id != id);
        self.acp_preferences.retain(|p| !belongs(&p.model));
        self.enabled_models.retain(|key| !belongs(key));
        if self.default_model.as_deref().is_some_and(belongs) {
            self.default_model = None;
        }
        if self.last_model.as_deref().is_some_and(belongs) {
            self.last_model = None;
        }
    }

    pub(super) fn check_acp(&self) -> io::Result<()> {
        let mut ids: std::collections::HashSet<_> = self
            .providers
            .iter()
            .map(|p| p.id.to_ascii_lowercase())
            .collect();
        for peer in &self.acp {
            peer.validate()
                .map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, msg))?;
            if !ids.insert(peer.id.to_ascii_lowercase()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("duplicate ACP provider {}", peer.id),
                ));
            }
        }
        let mut models = std::collections::HashSet::new();
        for preference in &self.acp_preferences {
            if !self.acp_id(&preference.model) || !models.insert(&preference.model) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid or duplicate ACP preference {}", preference.model),
                ));
            }
        }
        Ok(())
    }

    pub fn acp_providers(&self) -> &[AcpProvider] {
        &self.acp
    }
}
