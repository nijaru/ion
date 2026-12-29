//! Session-bound web tools. Authenticated search and public fetch never share a client.
use crate::config::SearchSettings;
use ion_agent::{Tool, ToolError};
use std::sync::Arc;
use transport::public_url;

mod evidence;
mod fetch;
mod html;
mod providers;
mod search;
mod snapshot;
#[cfg(test)]
mod tests;
mod transport;
mod view;

#[derive(Clone)]
pub struct WebTools {
    search: Arc<search::Search>,
    fetch: Arc<fetch::Fetch>,
}

impl WebTools {
    pub fn new(settings: &SearchSettings) -> Self {
        Self {
            search: Arc::new(search::Search::new(settings, Default::default())),
            fetch: Default::default(),
        }
    }
    pub fn with_search(&self, settings: &SearchSettings) -> Self {
        Self {
            search: Arc::new(search::Search::new(settings, self.search.limits.clone())),
            fetch: self.fetch.clone(),
        }
    }
    pub fn search(&self) -> Arc<dyn Tool> {
        self.search.clone()
    }
    pub fn fetch(&self) -> Arc<dyn Tool> {
        self.fetch.clone()
    }
}
impl Default for WebTools {
    fn default() -> Self {
        Self::new(&SearchSettings::default())
    }
}

fn failed(msg: impl Into<String>) -> ToolError {
    ToolError::Failed(msg.into())
}
fn invalid(msg: impl Into<String>) -> ToolError {
    ToolError::InvalidArgs(msg.into())
}
