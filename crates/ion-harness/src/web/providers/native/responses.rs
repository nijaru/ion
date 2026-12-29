use super::{Hit, Provider, Sources, ToolError, Url, Value, failed, json, rows, source};
use crate::web::transport::MAX_URL_CHARS;

fn malformed() -> ToolError {
    failed("Malformed OpenAI search response")
}

// A stream may carry items separately from the terminal response. Never
// publish provisional items after a truncated stream or failed search call.
pub(in crate::web) fn decode(
    body: &[u8],
    meta: &mut super::super::Metadata,
) -> Result<Value, ToolError> {
    let mut decoder = ion_ai::SseDecoder::new();
    let mut output = Vec::new();
    let mut terminal = None;
    let mut invalid = false;
    for chunk in body.chunks(8192).chain([&b"\n\n"[..]]) {
        for frame in decoder.feed(chunk) {
            let data = frame.data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            // A malformed provisional item invalidates the evidence, but keep
            // scanning the bounded stream for a terminal bill and response ID.
            let Ok(mut event) = serde_json::from_str::<Value>(data) else {
                invalid = true;
                continue;
            };
            if let Some(root) = event.get("response") {
                meta.record(root);
            }
            let Some(kind) = event["type"].as_str() else {
                invalid = true;
                continue;
            };
            match kind {
                "error" | "response.failed" | "response.incomplete" => {
                    meta.record(&event);
                    return Err(failed(format!("OpenAI search stream: {kind}")));
                }
                "response.output_item.done" => {
                    if output.len() >= 4096 || !event["item"].is_object() {
                        invalid = true;
                        continue;
                    }
                    output.push(event["item"].take());
                }
                "response.done" | "response.completed" => {
                    meta.record(&event);
                    let mut root = event
                        .get_mut("response")
                        .map(Value::take)
                        .unwrap_or_else(|| json!({}));
                    if !root.is_object() || terminal.is_some() {
                        return Err(malformed());
                    }
                    if root.get("status").is_none() {
                        root["status"] = json!("completed");
                    }
                    terminal = Some(root);
                }
                _ => (),
            }
        }
    }
    if invalid {
        return Err(malformed());
    }
    let mut root =
        terminal.ok_or_else(|| failed("OpenAI search stream ended before completion"))?;
    if rows(&root["output"]).is_empty() {
        root["output"] = Value::Array(output);
    }
    Ok(root)
}

fn clean(mut hit: Hit) -> Hit {
    if hit.url.chars().nth(MAX_URL_CHARS).is_none()
        && hit.url.contains("utm_source")
        && let Ok(mut url) = Url::parse(&hit.url)
        && url
            .query_pairs()
            .any(|(k, v)| k == "utm_source" && v == "openai")
    {
        let query = url
            .query()
            .unwrap_or_default()
            .split('&')
            .filter(|pair| *pair != "utm_source=openai")
            .collect::<Vec<_>>()
            .join("&");
        url.set_query((!query.is_empty()).then_some(&query));
        hit.url = url.into();
    }
    hit
}

pub(super) fn parse(p: Provider, root: &Value, sources: &mut Sources) -> Result<(), ToolError> {
    if (p == Provider::OpenAi || root.get("status").is_some()) && root["status"] != "completed" {
        return Err(failed(format!("{} search did not complete", p.label())));
    }
    for item in rows(&root["output"]) {
        match item["type"].as_str() {
            Some("web_search_call") => {
                if item.get("status").is_some_and(|v| v != "completed") {
                    return Err(failed(format!(
                        "{} search call did not complete",
                        p.label()
                    )));
                }
                for group in [
                    &item["action"]["sources"],
                    &item["sources"],
                    &item["results"],
                ] {
                    for record in rows(group) {
                        let mut hit = source(record);
                        if p == Provider::Meta
                            && record["type"] == "text_result"
                            && record["snippet"]
                                .as_str()
                                .is_some_and(|s| !s.trim().is_empty())
                        {
                            hit.kind = super::Excerpt::Retrieved;
                        }
                        sources.add(clean(hit), false)?;
                    }
                }
            }
            Some("message") => {
                for part in rows(&item["content"]) {
                    if part["type"] != "output_text" {
                        continue;
                    }
                    for annotation in rows(&part["annotations"]) {
                        if annotation["type"] == "url_citation" {
                            sources.add(clean(Hit::new(annotation, None, None)), true)?;
                        }
                    }
                }
            }
            _ => (),
        }
    }
    Ok(())
}
