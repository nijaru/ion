use std::{
    collections::BTreeSet,
    ffi::OsStr,
    process::Command,
    sync::{Arc, Mutex, MutexGuard},
};

use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default)]
pub struct ChildEnv {
    allow: Vec<String>,
    // The accepted policy is part of a tool's journal identity. It must
    // stay fixed even as other tasks tighten the rules for future spawns.
    deny: BTreeSet<String>,
    seen: Arc<Mutex<BTreeSet<String>>>,
}

impl ChildEnv {
    pub fn new(allow: Vec<String>, deny: Vec<String>) -> Self {
        let mut env = Self {
            allow,
            ..Self::default()
        };
        env.deny(deny);
        env
    }

    fn seen(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.seen.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// All clones, including tools already held by running tasks, enforce
    /// newly observed exclusions. No reload or rollback can remove one.
    pub(crate) fn observe(&self, names: impl IntoIterator<Item = String>) {
        let names = names
            .into_iter()
            .map(|name| name.to_ascii_uppercase())
            .collect::<Vec<_>>();
        self.seen().extend(names);
    }

    /// Tighten all clones and bind this copy to the resulting policy.
    pub fn deny(&mut self, names: impl IntoIterator<Item = String>) {
        self.observe(names);
        *self = self.latest();
    }

    pub(crate) fn latest(&self) -> Self {
        Self {
            allow: self.allow.clone(),
            deny: self.seen().clone(),
            seen: self.seen.clone(),
        }
    }

    /// Compare tool bindings, not the current launch-time exclusions.
    pub fn same_binding(&self, other: &Self) -> bool {
        self.allow == other.allow && self.deny == other.deny
    }

    pub(crate) fn with_allow(mut self, allow: &[String]) -> Self {
        self.allow.extend_from_slice(allow);
        self
    }

    pub(crate) fn fingerprint(&self) -> Option<String> {
        if self.allow.is_empty() && self.deny.is_empty() {
            return None;
        }
        let allow: BTreeSet<_> = self.allow.iter().map(|s| s.to_ascii_uppercase()).collect();
        let cfg = serde_json::json!([allow, self.deny]);
        Some(format!("{:x}", Sha256::digest(cfg.to_string())))
    }

    pub fn permits(&self, name: &OsStr) -> bool {
        let Some(name) = name.to_str() else {
            return false;
        };
        let name = name.to_ascii_uppercase();
        // Even a rejected config can name an account before it reaches
        // ToolScope::observe. MCP allow-lists must not bypass this boundary.
        if crate::config::search_key(&name) || self.seen().contains(&name) {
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
                | "AZURE_STORAGE_CONNECTION_STRING"
                | "AZURE_STORAGE_KEY"
                | "DATABASE_URL"
                | "PGPASSWORD"
                | "PGPASSFILE"
                | "POSTGRES_URL"
                | "MYSQL_PWD"
                | "MYSQL_URL"
                | "REDIS_URL"
                | "REDISCLI_AUTH"
                | "MONGODB_URI"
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
    fn connection_secrets_require_explicit_permission() {
        let defaults = ChildEnv::default();
        for key in [
            "DATABASE_URL",
            "PGPASSWORD",
            "REDIS_URL",
            "AZURE_STORAGE_CONNECTION_STRING",
            "MYSQL_PWD",
            "MONGODB_URI",
        ] {
            let name = OsStr::new(key);
            assert!(!defaults.permits(name), "{key}");
            let mut env = ChildEnv::new(vec![key.to_ascii_lowercase()], vec![]);
            assert!(env.permits(name));
            env.deny([key.into()]);
            assert!(!env.permits(name));
        }
    }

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
