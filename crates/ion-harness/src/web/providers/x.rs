use super::{Hit, Plan, Request, ToolError, date, failed, text};
use serde_json::Value;
use std::collections::HashMap;
use url::Url;

pub(super) fn plan(r: &Request) -> Result<Plan, &'static str> {
    if r.has_domains() {
        return Err("cannot filter web domains");
    }
    let social = r.x.as_ref().ok_or("requires x: {}")?;
    let mut terms = vec![r.query[0].clone()];
    match social.include_handles.as_slice() {
        [] => (),
        [user] => terms.push(format!("from:{user}")),
        many => terms.push(format!("(from:{})", many.join(" OR from:"))),
    }
    terms.extend(social.exclude_handles.iter().map(|h| format!("-from:{h}")));
    let mut url =
        Url::parse("https://api.x.com/2/tweets/search/recent").map_err(|_| "invalid endpoint")?;
    url.query_pairs_mut()
        .append_pair("query", &terms.join(" "))
        .append_pair("max_results", &r.max_results.max(10).to_string())
        .append_pair("post.fields", "created_at,author_id,public_metrics")
        .append_pair("expansions", "author_id")
        .append_pair("user.fields", "username,name");
    if let Some(from) = &r.date_range.from {
        url.query_pairs_mut()
            .append_pair("start_time", &date(from, false));
    }
    if let Some(to) = &r.date_range.to {
        url.query_pairs_mut()
            .append_pair("end_time", &date(to, true));
    }
    Ok(Plan::Get(url))
}

pub(super) fn parse(root: &Value) -> Result<Vec<Hit>, ToolError> {
    let bad = || failed("Invalid X response");
    let mut users = HashMap::new();
    if let Some(includes) = root.get("includes") {
        if !includes.is_object() {
            return Err(bad());
        }
        if let Some(list) = includes.get("users") {
            for row in list.as_array().ok_or_else(bad)? {
                if let (Some(id), Some(name)) = (row["id"].as_str(), row["username"].as_str())
                    && id.len() <= 100
                    && name.len() <= 100
                {
                    users.insert(id, name);
                }
            }
        }
    }
    if root.is_object()
        && root.get("data").is_none()
        && root.get("errors").is_none()
        && root.get("error").is_none()
    {
        return Ok(vec![]);
    }
    let posts = root["data"].as_array().ok_or_else(bad)?;
    if posts.len() > 4096 {
        return Err(bad());
    }
    let mut hits = Vec::new();
    for post in posts {
        let Some(id) = post["id"]
            .as_str()
            .filter(|s| !s.is_empty() && !matches!(*s, "." | "..") && s.len() <= 100)
        else {
            continue;
        };
        let mut url = Url::parse("https://x.com/i/web/status").map_err(|_| bad())?;
        url.path_segments_mut().map_err(|_| bad())?.push(id);
        let title = post["author_id"]
            .as_str()
            .and_then(|id| users.get(id))
            .map(|u| format!("@{u}"));
        let mut hit = Hit::new(post, text(&post["text"]), text(&post["created_at"]));
        hit.url = url.into();
        hit.title = title;
        hits.push(hit);
    }
    if !posts.is_empty() && hits.is_empty() {
        return Err(bad());
    }
    Ok(hits)
}
