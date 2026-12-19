use ion_ai::ModelRef;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ReplayPolicy;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFingerprint {
    pub name: String,
    pub schema_hash: [u8; 32],
    /// Bind each tool separately so a resumed child can inherit a subset
    /// without accepting a different implementation of the same schema.
    pub implementation_hash: [u8; 32],
    pub replay: ReplayPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authority {
    model: ModelRef,
    tools: Vec<ToolFingerprint>,
    #[serde(default)]
    scope: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
}

impl Authority {
    pub fn new(model: ModelRef, mut tools: Vec<ToolFingerprint>, scope: [u8; 32]) -> Self {
        tools.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Self {
            model,
            tools,
            scope,
            cwd: None,
        }
    }

    pub fn model(&self) -> &ModelRef {
        &self.model
    }

    pub fn tools(&self) -> &[ToolFingerprint] {
        &self.tools
    }

    pub fn with_cwd(mut self, cwd: &str) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    pub fn hash(&self) -> [u8; 32] {
        // Runtime scope already binds the cwd; display metadata must preserve existing proofs.
        let mut hash = Sha256::new();
        hash.update(b"ion authority v4\0");
        hash.update(serde_json::json!([self.model, self.tools, self.scope]).to_string());
        hash.finalize().into()
    }

    pub(crate) fn valid(&self) -> bool {
        self.tools.iter().all(|tool| !tool.name.is_empty())
            && self
                .tools
                .windows(2)
                .all(|pair| pair[0].name < pair[1].name)
    }

    pub fn tool(&self, name: &str) -> Option<&ToolFingerprint> {
        let i = self
            .tools
            .binary_search_by(|tool| tool.name.as_str().cmp(name))
            .ok()?;
        Some(&self.tools[i])
    }
}
