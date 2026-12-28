use std::{env, io};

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
}

crate::object::deserialize_object!(Entry);

#[derive(Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
struct Entry {
    id: String,
    command: Option<Vec<String>>,
    models_command: Option<Vec<String>>,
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
        }
    }

    fn validate(&self) -> Result<(), String> {
        if !valid_provider_id(&self.id)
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

impl Config {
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
        Ok(())
    }

    /// Detection does not launch programs or persist the ambient preset. An
    /// explicit connection (including an existing HTTP one) owns its namespace.
    pub fn acp_providers(&self) -> Vec<AcpProvider> {
        let mut peers = self.acp.clone();
        if !peers.iter().any(|p| p.id.eq_ignore_ascii_case(ANTIGRAVITY))
            && !self
                .providers
                .iter()
                .any(|p| p.id.eq_ignore_ascii_case(ANTIGRAVITY))
            && let Some(path) = env::var_os("PATH")
        {
            // Never auto-detect a workspace executable via a relative PATH entry.
            for dir in env::split_paths(&path).filter(|dir| dir.is_absolute()) {
                let program = dir.join(format!("agy{}", env::consts::EXE_SUFFIX));
                let Ok(meta) = program.metadata() else {
                    continue;
                };
                #[cfg(unix)]
                if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 == 0 {
                    continue;
                }
                if meta.is_file()
                    && let Some(name) = program.to_str()
                {
                    peers.push(AcpProvider::antigravity(name));
                    break;
                }
            }
        }
        peers
    }
}
