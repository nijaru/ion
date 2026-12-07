use std::{ffi::OsStr, process::Command};

use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct ChildEnv {
    allow: Vec<String>,
    deny: Vec<String>,
}

impl ChildEnv {
    pub fn new(allow: Vec<String>, deny: Vec<String>) -> Self {
        Self { allow, deny }
    }

    pub fn deny(&mut self, names: impl IntoIterator<Item = String>) {
        self.deny
            .extend(names.into_iter().map(|name| name.to_ascii_uppercase()));
        self.deny.sort_unstable();
        self.deny.dedup();
    }

    pub(crate) fn with_allow(mut self, allow: &[String]) -> Self {
        self.allow.extend_from_slice(allow);
        self
    }

    pub(crate) fn fingerprint(&self) -> Option<String> {
        if self.allow.is_empty() && self.deny.is_empty() {
            return None;
        }
        let keys = |xs: &[String]| {
            let mut keys: Vec<_> = xs.iter().map(|s| s.to_ascii_uppercase()).collect();
            keys.sort_unstable();
            keys.dedup();
            keys
        };
        let cfg = serde_json::json!([keys(&self.allow), keys(&self.deny)]);
        Some(format!("{:x}", Sha256::digest(cfg.to_string())))
    }

    pub fn permits(&self, name: &OsStr) -> bool {
        let Some(name) = name.to_str() else {
            return false;
        };
        let name = name.to_ascii_uppercase();
        if self.deny.iter().any(|key| key.eq_ignore_ascii_case(&name)) {
            return false;
        }
        if self.allow.iter().any(|key| key.eq_ignore_ascii_case(&name)) {
            return true;
        }
        !matches!(
            name.as_str(),
            "GH_TOKEN"
                | "GITHUB_TOKEN"
                | "GITHUB_PAT"
                | "AWS_ACCESS_KEY_ID"
                | "AWS_SECRET_ACCESS_KEY"
                | "AWS_CREDENTIAL_FILE"
                | "GOOGLE_APPLICATION_CREDENTIALS"
                | "SSH_AUTH_SOCK"
        ) && ![
            "_TOKEN",
            "_API_KEY",
            "_SECRET",
            "_SECRET_KEY",
            "_PASSWORD",
            "_PRIVATE_KEY",
            "_CREDENTIALS",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix))
    }

    pub fn apply(&self, cmd: &mut Command) {
        cmd.env_clear();
        cmd.envs(std::env::vars_os().filter(|(name, _)| self.permits(name)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_host_tokens_and_credentials_are_scrubbed() {
        let env = ChildEnv::new(
            vec!["ALLOW_TOKEN".into(), "DENY".into()],
            vec!["DENY".into()],
        );
        for key in [
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "NPM_TOKEN",
            "OPENROUTER_API_KEY",
            "DENY",
        ] {
            assert!(!env.permits(OsStr::new(key)), "{key}");
        }
        assert!(env.permits(OsStr::new("ALLOW_TOKEN")));
        assert!(env.permits(OsStr::new("PATH")));
    }
}
