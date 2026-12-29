use super::{Hit, Plan, Request, text};
use serde_json::{Value, json};

pub(super) fn plan(r: &Request) -> Result<Plan, &'static str> {
    let mut parts = vec![r.query[0].clone()];
    if !r.domains.include.is_empty() {
        parts.push(format!("site:{}", r.domains.include.join(" OR site:")))
    }
    parts.extend(r.domains.exclude.iter().map(|d| format!("-site:{d}")));
    // Operators are exclusive calendar days. Widen before enforcing exact UTC bounds locally.
    let (from, to) = r.date_range.bounds();
    if let Some(day) = from.and_then(|d| d.date_naive().pred_opt()) {
        parts.push(format!("after:{day}"))
    }
    if let Some(day) = to.and_then(|d| d.date_naive().succ_opt()) {
        parts.push(format!("before:{day}"))
    }
    let query = parts.join(" ");
    if query.chars().count() > 128 {
        return Err("composed query exceeds 128 characters including site/date operators");
    }
    Ok(Plan::Post(
        "https://api.deepseek.com/v1/tools/search",
        json!({"query":query,"count":r.max_results,"need_content":false}),
    ))
}
pub(super) fn hit(row: &Value) -> Hit {
    let summary = text(&row["summary"]);
    let is_summary = summary.is_some();
    let mut hit = Hit::new(
        row,
        summary.or_else(|| text(&row["snippet"])),
        text(&row["date"]),
    );
    hit.score = row["rerank_score"].as_f64().map(|v| (v / 3.).clamp(0., 1.));
    if is_summary {
        hit.kind = crate::web::evidence::Excerpt::Summary;
    }
    hit
}
