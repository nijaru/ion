use super::{Hit, Plan, Request, date, domain_fields, pieces, text};
use serde_json::{Value, json};

pub(super) fn plan(r: &Request, tier: &str) -> Plan {
    let mut body = json!({"query":r.query[0],"type":tier,"numResults":r.max_results,"contents":{"highlights":true}});
    if let Some(from) = &r.date_range.from {
        body["startPublishedDate"] = json!(date(from, false))
    }
    if let Some(to) = &r.date_range.to {
        body["endPublishedDate"] = json!(date(to, true))
    }
    domain_fields(&mut body, r);
    if let Some(goal) = &r.objective {
        body["objective"] = json!(goal);
    }
    Plan::Post("https://api.exa.ai/search", body)
}
pub(super) fn hit(row: &Value) -> Hit {
    let excerpt = pieces(&row["highlights"]).or_else(|| text(&row["text"]));
    let mut hit = Hit::new(row, excerpt, text(&row["publishedDate"]));
    hit.source_id = text(&row["id"]);
    hit.score = row["score"].as_f64().map(|v| v.clamp(0., 1.));
    if hit.excerpt.is_none() {
        hit.excerpt = text(&row["summary"]);
        hit.kind = crate::web::evidence::Excerpt::Summary;
    }
    hit
}
