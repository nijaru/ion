use super::{Hit, Plan, Request, pieces, text};
use serde_json::{Value, json};

pub(super) fn plan(r: &Request, tier: &str) -> Result<Plan, &'static str> {
    if r.date_range.to.is_some() || r.date_range.from.as_ref().is_some_and(|s| s.contains('T')) {
        return Err("supports only a date-only start, not an upper bound or timestamp");
    }
    let mut policy = json!({});
    if !r.domains.include.is_empty() {
        policy["include_domains"] = json!(r.domains.include)
    }
    if !r.domains.exclude.is_empty() {
        policy["exclude_domains"] = json!(r.domains.exclude)
    }
    if let Some(from) = &r.date_range.from {
        policy["after_date"] = json!(from)
    }
    let mut body = json!({
        "mode": tier,
        "search_queries": r.query,
        "advanced_settings": {"max_results":r.max_results},
        "max_chars_total": (r.max_results * 2000).clamp(2000,24000)
    });
    if r.has_domains() || r.date_range.any() {
        body["advanced_settings"]["source_policy"] = policy
    }
    if let Some(goal) = &r.objective {
        body["objective"] = json!(goal);
    }
    Ok(Plan::Post("https://api.parallel.ai/v1/search", body))
}
pub(super) fn hit(row: &Value) -> Hit {
    Hit::new(row, pieces(&row["excerpts"]), text(&row["publish_date"]))
}
