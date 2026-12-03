//! Model-visible loadout selection; never an OS sandbox or executor permission.

/// Application-selected model-visible tool loadout. Patterns use `*` as a
/// wildcard; exclusions win over inclusions. Selection narrows what the model can
/// call for this application; it is not an OS sandbox or authority grant.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(from = "StoredSelection", into = "StoredSelection")]
pub struct ToolSelection {
    current: Patterns,
    legacy: Patterns,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Patterns {
    // Match at least one pattern in every group, and none of the exclusions.
    include: Vec<Vec<String>>,
    exclude: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum StoredSelection {
    Current {
        current: Patterns,
        #[serde(default, skip_serializing_if = "Patterns::is_unrestricted")]
        legacy: Patterns,
    },
    Legacy(Patterns),
}

impl From<StoredSelection> for ToolSelection {
    fn from(stored: StoredSelection) -> Self {
        match stored {
            StoredSelection::Current { current, legacy } => Self { current, legacy },
            StoredSelection::Legacy(legacy) => Self {
                current: Patterns::default(),
                legacy,
            },
        }
    }
}

impl From<ToolSelection> for StoredSelection {
    fn from(selection: ToolSelection) -> Self {
        let ToolSelection { current, legacy } = selection;
        if current.is_unrestricted() && !legacy.is_unrestricted() {
            // Preserve the original payload for passive inspection and copies.
            Self::Legacy(legacy)
        } else {
            Self::Current { current, legacy }
        }
    }
}

impl ToolSelection {
    pub fn all() -> Self {
        Self::default()
    }

    /// Allow only matching tools. An empty inclusion allows no tools; use
    /// `all()` to leave inclusion unrestricted.
    pub fn include(patterns: impl IntoIterator<Item = String>) -> Self {
        let mut selection = Self::all();
        selection
            .current
            .include
            .push(patterns.into_iter().collect());
        selection
    }

    /// Replace current exclusions without removing inherited legacy rules.
    pub fn with_exclude(mut self, patterns: impl IntoIterator<Item = String>) -> Self {
        self.current.exclude = patterns.into_iter().collect();
        self
    }

    /// Apply an independent restriction; neither selection can enlarge the other.
    pub fn narrowed_by(mut self, restriction: &Self) -> Self {
        self.current.narrow_by(&restriction.current);
        self.legacy.narrow_by(&restriction.legacy);
        self
    }

    pub(super) fn has_inclusions(&self) -> bool {
        !self.current.include.is_empty() || !self.legacy.include.is_empty()
    }

    pub fn is_filtered(&self) -> bool {
        !self.current.is_unrestricted() || !self.legacy.is_unrestricted()
    }

    pub fn allows(&self, name: &str) -> bool {
        self.current.allows(name) && self.legacy.allows(name)
    }

    pub(super) fn allows_registration(&self, name: &str, prior_name: Option<&str>) -> bool {
        self.allows(name) && prior_name.is_none_or(|prior| self.legacy.allows(prior))
    }
}

impl Patterns {
    fn is_unrestricted(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    fn narrow_by(&mut self, other: &Self) {
        for group in &other.include {
            if !self.include.contains(group) {
                self.include.push(group.clone());
            }
        }
        for pattern in &other.exclude {
            if !self.exclude.contains(pattern) {
                self.exclude.push(pattern.clone());
            }
        }
    }

    fn allows(&self, name: &str) -> bool {
        let included = self.include.iter().all(|patterns| {
            patterns
                .iter()
                .any(|pattern| tool_name_matches(pattern, name))
        });
        included
            && !self
                .exclude
                .iter()
                .any(|pattern| tool_name_matches(pattern, name))
    }
}

/// Match an exact tool name or a pattern where only `*` is special.
/// A star matches any sequence of characters; other glob/regex syntax is literal.
pub fn tool_name_matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.as_bytes();
    let name = name.as_bytes();
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    let mut retry = 0;
    while n < name.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = n;
        } else if p < pattern.len() && pattern[p] == name[n] {
            p += 1;
            n += 1;
        } else if let Some(at) = star {
            p = at + 1;
            retry += 1;
            n = retry;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_restrictions_follow_only_the_renamed_registration() {
        for (include, exclude) in [
            (vec![], vec!["exec"]),
            (vec![], vec!["e*"]),
            (vec![vec!["b*"]], vec![]),
            (vec![vec!["exec"]], vec![]),
        ] {
            let stored = serde_json::json!({ "include": include, "exclude": exclude });
            let legacy = serde_json::from_value::<ToolSelection>(stored.clone()).unwrap();
            assert_eq!(serde_json::to_value(&legacy).unwrap(), stored);

            let fresh = ToolSelection::include(["bash".to_owned()]);
            assert!(fresh.allows_registration("bash", Some("exec")));
            let narrowed = fresh.narrowed_by(&legacy);
            assert!(!narrowed.allows_registration("bash", Some("exec")));
            let round_trip: ToolSelection =
                serde_json::from_value(serde_json::to_value(&narrowed).unwrap()).unwrap();
            assert_eq!(round_trip, narrowed);
            assert!(!round_trip.allows_registration("bash", Some("exec")));
            assert_eq!(
                round_trip.allows_registration("bash", None),
                legacy.allows("bash"),
            );
        }

        let legacy_allows_both: ToolSelection =
            serde_json::from_value(serde_json::json!({ "include": [["*"]], "exclude": [] }))
                .unwrap();
        assert!(legacy_allows_both.allows_registration("bash", Some("exec")));
    }
}
