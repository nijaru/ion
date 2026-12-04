//! Session-scoped MCP connections and deferred tools.

mod client;
mod config;
mod discovery;
mod http;
mod manager;
mod stdio;

pub use config::{McpConfig, McpConfigError};
pub use ion_runtime::ToolError as McpError;
pub use manager::McpManager;

fn clip(s: &str, cap: usize) -> &str {
    &s[..s.floor_char_boundary(cap.min(s.len()))]
}
