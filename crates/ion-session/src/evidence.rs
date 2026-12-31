//! Facts reported by the executor, independent of model text and artifact
//! retention. They describe a past observation, never a live capability.

use serde::{Deserialize, Serialize};

// Keep the common empty case one word in every journal record and notice.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolEvidence(Option<Box<Fact>>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Fact {
    Published(Vec<String>),
    Command(CommandReceipt),
    FinalReply(serde_json::Value),
    Summary(String),
    IncompleteSearch,
    MatchedPath { path: String, incomplete: bool },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandReceipt {
    /// Present for managed commands; a journal ID cannot control a process.
    pub id: Option<String>,
    /// Absent before settlement and for signal exits.
    pub exit_code: Option<i32>,
    pub diagnostic: String,
}

impl ToolEvidence {
    pub const MAX_FILES: usize = 16;
    pub const MAX_PATH: usize = 4096;
    pub const MAX_DIAGNOSTIC: usize = 1024;
    const MAX_SUMMARY: usize = 16 * 1024;

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// Paths in publication order, including a published prefix on failure.
    pub fn publication(paths: Vec<String>) -> Self {
        Self(Some(Box::new(Fact::Published(paths))))
    }

    pub fn published(&self) -> &[String] {
        match self.0.as_deref() {
            Some(Fact::Published(paths)) => paths,
            _ => &[],
        }
    }

    /// The successful call's validated arguments settle the turn after its batch.
    /// Keep them independent of model-view clipping and artifact retention.
    pub fn final_reply(args: serde_json::Value) -> Self {
        Self(Some(Box::new(Fact::FinalReply(args))))
    }

    pub fn reply(&self) -> Option<&serde_json::Value> {
        match self.0.as_deref()? {
            Fact::FinalReply(value) => Some(value),
            _ => None,
        }
    }

    pub fn command(receipt: CommandReceipt) -> Self {
        Self(Some(Box::new(Fact::Command(receipt))))
    }

    pub fn receipt(&self) -> Option<&CommandReceipt> {
        match self.0.as_deref()? {
            Fact::Command(command) => Some(command),
            _ => None,
        }
    }

    /// Traversal missed potential matches, unlike a page with a valid cursor.
    pub fn incomplete_search() -> Self {
        Self(Some(Box::new(Fact::IncompleteSearch)))
    }

    pub fn search_incomplete(&self) -> bool {
        matches!(
            self.0.as_deref(),
            Some(
                Fact::IncompleteSearch
                    | Fact::MatchedPath {
                        incomplete: true,
                        ..
                    }
            )
        )
    }

    /// A read-only spelling substitution. Keep traversal completeness
    /// independent of the path, even when the model preview is clipped.
    pub fn matched_path(path: String, incomplete: bool) -> Self {
        Self(Some(Box::new(Fact::MatchedPath { path, incomplete })))
    }

    pub fn read_paths<'a>(&'a self, requested: &'a [String]) -> &'a [String] {
        match self.0.as_deref() {
            Some(Fact::MatchedPath { path, .. }) => std::slice::from_ref(path),
            _ => requested,
        }
    }

    /// A display summary, independent of the exact model-facing result.
    pub fn summary(mut text: String) -> Self {
        text.truncate(text.floor_char_boundary(Self::MAX_SUMMARY));
        Self(Some(Box::new(Fact::Summary(text))))
    }

    pub fn preview(&self) -> Option<&str> {
        match self.0.as_deref()? {
            Fact::Summary(text) => Some(text),
            _ => None,
        }
    }

    pub fn identify_command(&mut self, id: String) {
        match self.0.as_deref_mut() {
            Some(Fact::Command(command)) => command.id = Some(id),
            None => {
                *self = Self::command(CommandReceipt {
                    id: Some(id),
                    ..Default::default()
                })
            }
            Some(
                Fact::Published(_)
                | Fact::FinalReply(_)
                | Fact::Summary(_)
                | Fact::IncompleteSearch
                | Fact::MatchedPath { .. },
            ) => {}
        }
    }

    pub(crate) fn valid(&self) -> bool {
        match self.0.as_deref() {
            None | Some(Fact::IncompleteSearch) => true,
            Some(Fact::MatchedPath { path, .. }) => {
                !path.is_empty() && path.len() <= Self::MAX_PATH
            }
            Some(Fact::FinalReply(args)) => args.is_object(),
            Some(Fact::Summary(text)) => text.len() <= Self::MAX_SUMMARY,
            Some(Fact::Published(paths)) => {
                (1..=Self::MAX_FILES).contains(&paths.len())
                    && paths
                        .iter()
                        .all(|p| !p.is_empty() && p.len() <= Self::MAX_PATH)
            }
            Some(Fact::Command(receipt)) => {
                receipt
                    .id
                    .as_ref()
                    .is_none_or(|id| !id.is_empty() && id.len() <= 128)
                    && receipt.diagnostic.len() <= Self::MAX_DIAGNOSTIC
            }
        }
    }
}
