//! Session-bound web tools. Authenticated search and public fetch never share a client.
use crate::config::SearchSettings;
use ion_agent::{Tool, ToolError};
use std::sync::Arc;
use transport::public_url;

mod documents;
mod evidence;
mod fetch;
mod html;
mod models;
pub use models::{SearchModels, SearchStatus, SearchTarget};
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
    pub fn new(settings: &SearchSettings, models: SearchModels) -> Self {
        Self {
            search: Arc::new(search::Search::new(settings, Default::default(), models)),
            fetch: Default::default(),
        }
    }
    pub fn models(&self) -> &SearchModels {
        &self.search.models
    }
    pub fn status(&self, selection: crate::ToolSelection<'_>) -> SearchStatus {
        self.search.status(selection)
    }
    pub fn with_search(&self, settings: &SearchSettings, models: SearchModels) -> Self {
        Self {
            search: Arc::new(search::Search::new(
                settings,
                self.search.limits.clone(),
                models,
            )),
            fetch: self.fetch.clone(),
        }
    }
    /// Full reload clears the fetch snapshot cache while preserving account-keyed
    /// search rate limits and cooldowns.
    pub fn reload_search(&self, settings: &SearchSettings, models: SearchModels) -> Self {
        Self {
            search: Arc::new(search::Search::new(
                settings,
                self.search.limits.clone(),
                models,
            )),
            fetch: Default::default(),
        }
    }
    pub fn search(&self) -> Option<Arc<dyn Tool>> {
        self.search
            .eligible()
            .then(|| self.search.clone() as Arc<dyn Tool>)
    }
    pub fn fetch(&self) -> Arc<dyn Tool> {
        self.fetch.clone()
    }
}
impl Default for WebTools {
    fn default() -> Self {
        Self::new(&SearchSettings::default(), SearchModels::default())
    }
}

fn failed(msg: impl Into<String>) -> ToolError {
    ToolError::Failed(msg.into())
}
fn invalid(msg: impl Into<String>) -> ToolError {
    ToolError::InvalidArgs(msg.into())
}
