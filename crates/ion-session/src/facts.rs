//! Descriptions of requested work, not authority or proof of execution.
use std::{borrow::Cow, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    OperatorCall,
    transcript::{bounded_target, path_target, single_line_target},
};

pub(crate) mod legacy;

/// A present `Other` deliberately suppresses all historical name inference.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolFacts {
    #[default]
    Other,
    Label(String),
    Read {
        paths: Vec<String>,
        /// Search scope can differ from its display label.
        label: Option<String>,
    },
    /// Requested paths. Only a publication receipt establishes a change.
    Change(Vec<String>),
    Command(String),
    Control {
        id: String,
        target: String,
        /// Safe to show in operator history; never includes input data.
        operator_label: String,
    },
    /// Include children's verdicts through consecutive groups, never their commands or output.
    Group,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportInfo {
    pub tool: String,
    pub preview: Option<String>,
}

impl ToolFacts {
    pub(crate) fn resolve<'a>(stored: Option<&'a Self>, tool: &str, args: &Value) -> Cow<'a, Self> {
        stored.map_or_else(|| Cow::Owned(legacy::facts(tool, args)), Cow::Borrowed)
    }

    pub(crate) fn observation<'a>(
        stored: Option<&'a Self>,
        tool: &str,
        args: &Value,
        nested: bool,
    ) -> Cow<'a, Self> {
        stored.map_or_else(
            || Cow::Owned(legacy::observation(tool, args, nested)),
            Cow::Borrowed,
        )
    }

    pub fn target(&self, cwd: Option<&Path>) -> Option<String> {
        match self {
            Self::Other | Self::Group => None,
            Self::Label(label)
            | Self::Read {
                label: Some(label), ..
            } => Some(bounded_target(label)),
            Self::Command(command) => {
                let text = command.trim();
                (!text.is_empty()).then(|| single_line_target(text))
            }
            Self::Control { target, .. } => Some(target.clone()),
            Self::Read { paths, .. } | Self::Change(paths) => {
                let mut names = path_target(paths.first()?, cwd);
                if paths.len() == 1 {
                    return Some(names);
                }
                for path in &paths[1..] {
                    names.push_str(", ");
                    names.push_str(&path_target(path, cwd));
                    names = bounded_target(&names);
                }
                Some(bounded_target(&format!("{} files: {names}", paths.len())))
            }
        }
    }

    pub(crate) fn operator_label(call: &OperatorCall, stored: Option<&Self>) -> String {
        let prefix = if call.include_in_context { "!" } else { "!!" };
        let facts = stored.map_or_else(
            || Cow::Owned(legacy::operator(&call.tool, &call.args)),
            Cow::Borrowed,
        );
        match facts.as_ref() {
            Self::Control { operator_label, .. } => operator_label.clone(),
            Self::Command(command) => {
                // A leading bang in a shared command must not become the local-only !! prefix.
                let space = if call.include_in_context && command.starts_with('!') {
                    " "
                } else {
                    ""
                };
                format!("{prefix}{space}{command}")
            }
            _ => format!("{prefix}{} {}", call.tool, call.args),
        }
    }
}
