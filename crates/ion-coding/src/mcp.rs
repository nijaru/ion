//! Session-scoped MCP connections and deferred tools.

mod client;
mod config;
mod discovery;
mod http;
mod manager;
mod stdio;

use base64::{Engine, engine::general_purpose::STANDARD};
use ion_wire::ImageData;
use serde_json::Value;

fn content(val: &Value, cap: usize) -> (String, Vec<ImageData>) {
    let mut lines = Vec::new();
    let mut images = Vec::new();
    let mut room = ion_runtime::TOOL_IMAGE_BYTES;
    for block in val["content"].as_array().into_iter().flatten() {
        let (item, key) = match block["type"].as_str() {
            Some("resource") => (&block["resource"], "blob"),
            Some("image" | "text") => (block, "data"),
            _ => {
                lines.push("[Unsupported MCP block omitted]".into());
                continue;
            }
        };
        if let Some(text) = item["text"].as_str() {
            lines.push(text.to_owned());
            continue;
        }
        let mime = item["mimeType"].as_str().unwrap_or_default();
        let data = item[key].as_str().unwrap_or_default();
        if matches!(
            mime,
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) && !data.is_empty()
            && data.len() + mime.len() <= room
            && STANDARD.decode(data).is_ok()
        {
            room -= data.len() + mime.len();
            images.push(ImageData {
                media_type: mime.into(),
                data_b64: data.into(),
            });
            lines.push(format!("[Attached {mime}]"));
        } else if mime.starts_with("text/")
            && !data.is_empty()
            && let Some(text) = STANDARD
                .decode(data)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        {
            lines.push(text);
        } else {
            lines.push("[Invalid or unsupported MCP media omitted]".into());
        }
    }
    if let Some(value) = val.get("structuredContent") {
        lines.push(value.to_string());
    }
    let mut text = lines.join("\n");
    if text.len() > cap {
        let note = clip("\n[MCP output truncated]", cap);
        text.truncate(text.floor_char_boundary(cap - note.len()));
        text.push_str(note);
    }
    (text, images)
}

#[test]
fn multimodal_content_keeps_binary_out_of_text() {
    let val = serde_json::json!({"content":[{"type":"text","text":"hello"},{"type":"image","mimeType":"image/png","data":"YWJj"},{"type":"resource","resource":{"text":"notes"}}],"structuredContent":{"n":1}});
    let (text, images) = content(&val, 100);
    assert_eq!(text, "hello\n[Attached image/png]\nnotes\n{\"n\":1}");
    assert_eq!(images[0].data_b64, "YWJj");
}

pub use config::{McpConfig, McpConfigError};
pub use ion_runtime::ToolError as McpError;
pub use manager::McpManager;

fn clip(s: &str, cap: usize) -> &str {
    &s[..s.floor_char_boundary(cap.min(s.len()))]
}
