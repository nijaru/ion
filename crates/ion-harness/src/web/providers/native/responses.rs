use super::{Hit, Provider, Sources, ToolError, Url, Value, failed, json, rows, source};

fn malformed() -> ToolError {
    failed("Malformed OpenAI search response")
}

// A stream may carry items separately from the terminal response. Never
// publish provisional items after a truncated stream or failed search call.
pub(super) fn decode(body: &[u8]) -> Result<Value, ToolError> {
    if body.trim_ascii_start().starts_with(b"{") {
        return serde_json::from_slice(body).map_err(|_| malformed());
    }
    let mut decoder = ion_ai::SseDecoder::new();
    let mut output = Vec::new();
    let mut terminal = None;
    for chunk in body.chunks(8192).chain([&b"\n\n"[..]]) {
        for frame in decoder.feed(chunk) {
            let data = frame.data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let mut event: Value = serde_json::from_str(data).map_err(|_| malformed())?;
            match event["type"].as_str().ok_or_else(malformed)? {
                "error" | "response.failed" | "response.incomplete" => {
                    return Err(failed("OpenAI search stream failed or incomplete"));
                }
                "response.output_item.done" => {
                    if output.len() >= 4096 || !event["item"].is_object() {
                        return Err(malformed());
                    }
                    output.push(event["item"].take());
                }
                "response.done" | "response.completed" => {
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
    let mut root =
        terminal.ok_or_else(|| failed("OpenAI search stream ended before completion"))?;
    if rows(&root["output"]).is_empty() {
        root["output"] = Value::Array(output);
    }
    Ok(root)
}

fn clean(mut hit: Hit) -> Hit {
    if hit.url.len() <= 4096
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
                            && record["snippet"].is_string()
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
