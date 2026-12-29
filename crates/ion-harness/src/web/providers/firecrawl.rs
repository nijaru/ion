use super::{Hit, Plan, Request, domain_fields, text};
use serde_json::{Value, json};

pub(super) fn plan(r: &Request) -> Result<Plan, &'static str> {
    if !r.domains.include.is_empty() && !r.domains.exclude.is_empty() {
        return Err("cannot combine include and exclude domains");
    }
    let mut body = json!({"query":r.query[0],"limit":r.max_results,"sources":[{"type":"web"}]});
    domain_fields(&mut body, r);
    Ok(Plan::Post("https://api.firecrawl.dev/v2/search", body))
}
pub(super) fn hit(row: &Value) -> Hit {
    Hit::new(row, text(&row["description"]), None)
}
