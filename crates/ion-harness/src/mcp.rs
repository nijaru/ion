//! Session-scoped MCP connections and deferred tools.

mod client;
mod config;
mod discovery;
mod http;
mod manager;
mod stdio;

use base64::{Engine, engine::general_purpose::STANDARD};
use ion_ai::ImageData;
use serde_json::Value;

fn content(val: &Value, cap: usize) -> (String, Vec<ImageData>, bool) {
    let mut lines = Vec::new();
    let mut images = Vec::new();
    let mut room = ion_agent::TOOL_IMAGE_BYTES;
    let structured = val.get("structuredContent");
    for block in val["content"].as_array().into_iter().flatten() {
        let (item, key) = match block["type"].as_str() {
            Some("resource_link") => {
                let name = block["name"].as_str().unwrap_or_default();
                let uri = block["uri"].as_str().unwrap_or_default();
                let mut link = format!("{name}: {uri}");
                if let Some(mime) = block["mimeType"].as_str() {
                    link.push_str(&format!(" ({mime})"));
                }
                if let Some(desc) = block["description"].as_str() {
                    link.push_str(&format!("\n{desc}"));
                }
                lines.push(link);
                continue;
            }
            Some("resource") => (&block["resource"], "blob"),
            Some("image" | "text") => (block, "data"),
            _ => {
                lines.push("[Unsupported MCP block omitted]".into());
                continue;
            }
        };
        let image = block["type"] == "image";
        if !image && let Some(text) = item["text"].as_str() {
            // MCP servers often mirror the structured result as JSON for text-only
            // clients. Keep one compact copy, without rewriting the raw artifact.
            if block["type"] == "text"
                && val["isError"] != true
                && let Some(value) = structured
                && serde_json::from_str::<Value>(text).is_ok_and(|parsed| parsed == *value)
            {
                continue;
            }
            lines.push(text.to_owned());
            continue;
        }
        let mime = item["mimeType"].as_str().unwrap_or_default();
        let data = item[key].as_str().unwrap_or_default();
        if mime.starts_with("image/")
            && data.len() + mime.len() <= room
            && STANDARD
                .decode(data)
                .is_ok_and(|buf| crate::image_mime(&buf) == Some(mime))
        {
            room -= data.len() + mime.len();
            images.push(ImageData {
                media_type: mime.into(),
                data_b64: data.into(),
            });
            lines.push(format!("[Attached {mime}]"));
        } else if !image
            && mime.starts_with("text/")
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
    if let Some(value) = structured {
        lines.push(value.to_string());
    }
    let mut text = lines.join("\n");
    let truncated = text.len() > cap;
    if truncated {
        const NOTE: &str = "\n[MCP output truncated]";
        text.truncate(text.floor_char_boundary(cap.saturating_sub(NOTE.len())));
        if cap >= NOTE.len() {
            text.push_str(NOTE);
        }
    }
    (text, images, truncated)
}

#[test]
fn structured_content_only_replaces_equivalent_success_text() {
    let structured = serde_json::json!({"a":1,"b":[2]});
    let mirror = r#"{ "b": [2], "a": 1 }"#;
    let mut val = serde_json::json!({
        "content":[{"type":"text","text":"details"}, {"type":"text","text":mirror},
                   {"type":"text","text":"{\"a\":2}"}],
        "structuredContent":structured,
    });
    let expected = format!("details\n{{\"a\":2}}\n{structured}");
    let (text, _, truncated) = content(&val, expected.len());
    assert_eq!(text, expected);
    assert!(!truncated);
    assert_eq!(val["content"][1]["text"], mirror);
    val["isError"] = Value::Bool(true);
    assert_eq!(
        content(&val, 1024).0,
        format!("details\n{mirror}\n{{\"a\":2}}\n{structured}")
    );
}

#[test]
fn zero_budget_distinguishes_omitted_mcp_text_from_silence() {
    for value in ["evidence", ""] {
        let val = serde_json::json!({"content":[{"type":"text", "text":value}]});
        let (text, _, truncated) = content(&val, 0);
        assert!(text.is_empty());
        assert_eq!(truncated, !value.is_empty());
    }
}

#[test]
fn multimodal_content_keeps_binary_out_of_text() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let val = serde_json::json!({"content":[{"type":"text","text":"hello"},{"type":"image","mimeType":"image/png","data":png},{"type":"resource","resource":{"text":"notes"}}],"structuredContent":{"n":1}});
    let (text, images, _) = content(&val, 100);
    assert_eq!(text, "hello\n[Attached image/png]\nnotes\n{\"n\":1}");
    assert_eq!(images[0].data_b64, png);
}

#[test]
fn invalid_and_mismatched_images_are_omitted() {
    for (mime, data) in [
        ("image/png", "YWJj"),
        (
            "image/png",
            "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7",
        ),
        ("image/png", "iVBORw0KGgo="),
        ("image/png", "!"),
        ("image/gif", "R0lGODlh"),
        ("image/webp", "UklGRgQAAABXRUJQ"),
        ("image/jpeg", "/9j/2Q=="),
    ] {
        let val = serde_json::json!({"content":[{"type":"image","mimeType":mime,"data":data}]});
        let (text, images, _) = content(&val, 100);
        assert!(images.is_empty());
        assert!(text.contains("omitted"));
    }
}

#[test]
fn resource_links_keep_metadata() {
    let val = serde_json::json!({"content":[
        {"type":"resource_link","name":"Guide","uri":"docs://guide","mimeType":"text/plain","description":"Start here"},
        {"type":"resource_link","name":"Index","uri":"docs://index"}
    ]});
    assert_eq!(
        content(&val, 100).0,
        "Guide: docs://guide (text/plain)\nStart here\nIndex: docs://index"
    );
}

pub use config::{McpConfig, McpConfigError};
pub use ion_agent::ToolError as McpError;
pub use manager::McpManager;

fn clip(s: &str, cap: usize) -> &str {
    &s[..s.floor_char_boundary(cap.min(s.len()))]
}
