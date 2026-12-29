use super::{
    SearchModels, SearchStatus, SearchTarget, evidence, failed, invalid,
    providers::{self, Account, Limits, Metadata, Plan, Provider, Reply, native},
    transport,
};
use crate::{
    config::{IonHome, SearchRoute, SearchSettings},
    spec,
};
use ion_agent::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput, ToolSpec};
use reqwest::{Response, header::HeaderValue};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

mod request;
pub(super) use request::{Request, instant};

#[derive(Clone)]
struct Binding {
    route: Provider,
    product: Provider,
    identity: [u8; 32],
    account: Account,
    auth: Auth,
}

#[derive(Clone)]
enum Auth {
    Connection(Arc<SearchTarget>, IonHome),
    Direct(Option<(&'static str, HeaderValue)>),
}

impl Binding {
    fn resolve(
        route: &SearchRoute,
        models: &SearchModels,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let id = route.provider();
        let (product, auth, identity, account) = if let Some(name) = route.credential() {
            let key = api_key(id, lookup(name)?)?;
            (
                id,
                Auth::Direct(Some(key)),
                json!(route),
                Account::Environment(name.into()),
            )
        } else if id == Provider::Firecrawl {
            (id, Auth::Direct(None), json!(route), Account::Keyless)
        } else {
            let (adapter, target, home) = models.connection(id)?;
            (
                adapter.product(),
                Auth::Connection(target.clone(), home.clone()),
                target.identity(),
                target.account(adapter)?,
            )
        };
        Some(Self {
            route: id,
            product,
            identity: Sha256::digest(identity.to_string()).into(),
            account,
            auth,
        })
    }
}

fn api_key(id: Provider, raw: String) -> Option<(&'static str, HeaderValue)> {
    let key = raw.trim();
    if key.is_empty() || !key.is_ascii() || key.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    let (name, mut value) = match id {
        Provider::DeepSeek => (
            "authorization",
            HeaderValue::from_str(&format!("Bearer {key}")).ok()?,
        ),
        Provider::Brave => ("x-subscription-token", HeaderValue::from_str(key).ok()?),
        _ => ("x-api-key", HeaderValue::from_str(key).ok()?),
    };
    value.set_sensitive(true);
    Some((name, value))
}

#[derive(Clone)]
pub(super) struct Search {
    settings: SearchSettings,
    routes: Vec<Binding>,
    pub models: SearchModels,
    pub limits: Arc<Limits>,
}

#[derive(Debug)]
pub(super) enum SendError {
    Network,
    Timeout,
}
const TIMEOUT: Duration = Duration::from_secs(60);

fn malformed(err: ToolError) -> ToolError {
    failed(format!("malformed evidence: {err}"))
}

#[derive(Default)]
struct History {
    earlier: Vec<String>,
    skipped: Vec<String>,
    current: Option<Metadata>,
}
impl History {
    fn failure(self, err: ToolError) -> ToolError {
        let ToolError::Failed(reason) = err else {
            return err;
        };
        let mut detail = match &self.current {
            Some(meta) => meta.summary(&reason, true),
            None => reason,
        };
        if !self.earlier.is_empty() {
            detail.push_str(&format!("; earlier attempts: {}", self.earlier.join("; ")));
        }
        if !self.skipped.is_empty() {
            detail.push_str(&format!("; skipped: {}", self.skipped.join("; ")));
        }
        ToolError::Observed {
            evidence: ion_session::ToolEvidence::summary(detail.clone()),
            source: Box::new(failed(detail)),
        }
    }
}

impl Search {
    pub fn new(settings: &SearchSettings, limits: Arc<Limits>, models: SearchModels) -> Self {
        Self::bind(settings, limits, models, |name| std::env::var(name).ok())
    }
    pub fn bind(
        settings: &SearchSettings,
        limits: Arc<Limits>,
        models: SearchModels,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let routes = settings
            .providers()
            .iter()
            .filter_map(|route| Binding::resolve(route, &models, &lookup))
            .collect();
        Self {
            settings: settings.clone(),
            routes,
            models,
            limits,
        }
    }
    pub fn eligible(&self) -> bool {
        !matches!(self.models, SearchModels::Peer) && !self.routes.is_empty()
    }
    fn has(&self, id: Provider) -> bool {
        self.routes.iter().any(|b| b.route == id)
    }

    pub fn status(&self, selection: crate::ToolSelection<'_>) -> SearchStatus {
        let selected = selection.selects_search();
        let installed = selected && self.eligible();
        let configured = self.settings.providers();
        let routes: Vec<_> = configured
            .iter()
            .map(|r| self.models.describe(r, self.has(r.provider())))
            .collect();
        let state = if matches!(self.models, SearchModels::Peer) {
            "Managed by ACP peer".into()
        } else if selection.locks("web_search") {
            "Locked".into()
        } else if !selected {
            "Off".into()
        } else if let Some(i) = configured.iter().position(|r| self.has(r.provider())) {
            format!("On · {}", routes[i].label)
        } else {
            "Unavailable".into()
        };
        let options = Provider::ALL
            .iter()
            .map(|&id| {
                if let Some(i) = configured.iter().position(|r| r.provider() == id) {
                    return (configured[i].clone(), routes[i].clone());
                }
                let route = SearchRoute::new(id);
                let ready = Binding::resolve(&route, &self.models, |name| std::env::var(name).ok())
                    .is_some();
                let status = self.models.describe(&route, ready);
                (route, status)
            })
            .collect();
        SearchStatus {
            settings: self.settings.clone(),
            selected,
            installed,
            state,
            routes,
            options,
        }
    }

    pub async fn run(
        &self,
        input: Value,
        ctx: &ToolContext,
        send: impl AsyncFn(reqwest::Client, reqwest::Request) -> Result<Response, SendError>,
    ) -> Result<ToolOutput, ToolError> {
        let start = Instant::now();
        let request = Request::parse(input)?;
        let mut history = History::default();
        let result = tokio::select! {biased;
            _=ctx.cancel.cancelled()=>return Err(ToolError::Cancelled),
            _=tokio::time::sleep_until(start + TIMEOUT)=>Err(failed("Web search timed out")),
            result=self.dispatch(&request,ctx,start,send,&mut history)=>result,
        };
        result.map_err(|err| history.failure(err))
    }
    async fn dispatch(
        &self,
        r: &Request,
        ctx: &ToolContext,
        start: Instant,
        send: impl AsyncFn(reqwest::Client, reqwest::Request) -> Result<Response, SendError>,
        history: &mut History,
    ) -> Result<ToolOutput, ToolError> {
        let deadline = start + TIMEOUT;
        let mut attempted = Vec::new();
        let reasons = &mut history.skipped;
        for binding in &self.routes {
            let p = binding.product;
            let account = &binding.account;
            let id = p.id();
            // Two grants may authorize the same request. Keep both for status
            // and child inheritance, but never repeat a refused attempt.
            if attempted.contains(&(id, account)) {
                continue;
            }
            let plan = match providers::plan(p, r) {
                Ok(plan) => plan,
                Err(reason) => {
                    reasons.push(format!("{id}: {reason}"));
                    continue;
                }
            };
            if let Err(delay) = self.limits.admit(p, account).await {
                reasons.push(format!(
                    "{id}: quota cooldown; {}",
                    providers::retry_note(delay)
                ));
                continue;
            }
            // Only the auth layer's validated Codex loopback override can be HTTP.
            let loopback = matches!(&binding.auth, Auth::Connection(t, _) if t.codex_loopback());
            let client = transport::client()
                .https_only(!loopback)
                .build()
                .map_err(|_| failed("Cannot initialize HTTPS"))?;
            let model = match plan {
                Plan::Model(a) => Some(a),
                Plan::Post(..) | Plan::Get(_) => None,
            };
            let request = match &binding.auth {
                Auth::Direct(key) => plan.request(&client, key.as_ref()),
                Auth::Connection(target, home) => {
                    if binding.route == Provider::Native
                        && ctx
                            .active_model()
                            .is_some_and(|active| !target.matches(active))
                    {
                        reasons.push("native: active model changed".into());
                        continue;
                    }
                    let (key, account) = match target.credential(home).await {
                        Ok(auth) => auth,
                        Err(reason) => {
                            reasons.push(format!("{id}: {reason}"));
                            continue;
                        }
                    };
                    native::request(&client, plan, target, r, &key, account.as_deref())
                        .map_err(failed)?
                }
            }
            .build()
            .map_err(|_| failed("Cannot construct search request"))?;
            // A refusal and the next send can happen within a single poll.
            if ctx.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(failed("Web search timed out"));
            }
            attempted.push((id, account));
            let meta = history.current.insert(Metadata::new(p, &request));
            let response = match send(client.clone(), request).await {
                Ok(response) => response,
                Err(SendError::Network) if p == Provider::Firecrawl => {
                    history.earlier.push(meta.summary("network failure", false));
                    history.current = None;
                    continue;
                }
                Err(SendError::Network) => return Err(failed("network failure; usage unknown")),
                Err(SendError::Timeout) => return Err(failed("timed out")),
            };
            if ctx.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            meta.headers(&response, &self.limits, account);
            let body = transport::body(response, 4 << 20).await?;
            let payload = match meta.decode(&body, model == Some(native::Adapter::OpenAi))? {
                Reply::Evidence(payload) => payload,
                Reply::Refused(reason) => {
                    history.earlier.push(meta.summary(reason, false));
                    history.current = None;
                    continue;
                }
            };
            let request_id = meta.request_id()?.map(str::to_owned);
            let mut warnings = Vec::from_iter(meta.retry_warning());
            warnings.extend(history.earlier.iter().cloned());
            let mut results = match model {
                Some(adapter) => native::parse(adapter, &payload, &mut warnings)?,
                None => providers::parse(p, &payload).map_err(malformed)?,
            };
            // Reject reflected credentials before any link probes or clipping.
            if meta.reflected(|key| results.iter().any(|hit| hit.contains(key))) {
                return Err(failed("Unsafe search response"));
            }
            if model == Some(native::Adapter::Gemini) {
                native::resolve(&mut results, r.max_results, deadline, &client, &send).await;
            }
            let mut report = evidence::Report {
                provider: p,
                attempted: attempted.iter().map(|(id, _)| *id).collect(),
                warnings,
                request_id,
                elapsed: start.elapsed(),
                results,
            };
            report.normalize(r).map_err(malformed)?;
            let out = report.render(r, meta, ctx.byte_budget.min(45_000));
            if meta.reflected(|key| {
                out.model_view.contains(key)
                    || out.evidence.preview().is_some_and(|s| s.contains(key))
            }) {
                return Err(failed("Unsafe search response"));
            }
            return Ok(out);
        }
        if let Some(last) = history.earlier.pop() {
            return Err(failed(last));
        }
        let advice = if r.query.len() > 1 {
            "retry with one query or configure a batch route"
        } else {
            "check search.providers, credentials and filters"
        };
        Err(failed(format!("No eligible search provider; {advice}")))
    }
}
impl Tool for Search {
    fn for_other_model(&self) -> ion_agent::ChildBinding {
        use ion_agent::ChildBinding;
        if !self.has(Provider::Native) {
            return ChildBinding::Inherit;
        }
        let mut child = self.clone();
        child.models = SearchModels::default();
        child.routes.retain(|b| b.route != Provider::Native);
        if child.eligible() {
            ChildBinding::Replace(Arc::new(child))
        } else {
            ChildBinding::Omit
        }
    }
    fn execution_identity(&self) -> String {
        let eligible: Vec<_> = self
            .routes
            .iter()
            .map(|b| (b.product.id(), b.identity))
            .collect();
        format!(
            "ion:web_search:v6:{:x}",
            Sha256::digest(json!([self.settings, eligible]).to_string())
        )
    }
    fn facts(&self, input: &Value) -> ion_session::ToolFacts {
        if let Some(batch) = input["query"].as_array() {
            return crate::facts::label(
                &json!({"query":batch.iter().take(3).filter_map(Value::as_str).collect::<Vec<_>>().join(" | ")}),
                &["query"],
            );
        }
        crate::facts::label(input, &["query"])
    }
    fn spec(&self) -> ToolSpec {
        let term = json!({"type":"string","minLength":1,"maxLength":2000});
        let parallel = self.routes.iter().any(|b| b.product.parallel());
        let exa = self.routes.iter().any(|b| b.product.exa());
        let query = if parallel {
            json!({"anyOf":[term,{"type":"array","items":term,"uniqueItems":true,"minItems":1,"maxItems":3}],"description":"One query or related queries for one ranked result set (2000 characters combined)."})
        } else {
            term.clone()
        };
        let list = json!({"type":"array","maxItems":20,"items":{"type":"string","minLength":1,"maxLength":253}});
        let mut fields = json!({
            "query":query,"max_results":{"type":"integer","minimum":1,"maximum":20,"default":8},
            "domains":{"type":"object","additionalProperties":false,"properties":{"include":list,"exclude":list}}
        });
        if parallel || exa {
            fields["objective"] = term;
            let date = json!({"type":"string","minLength":1,"maxLength":64,"description":"Inclusive UTC day (YYYY-MM-DD) or timestamp with timezone"});
            let bounds = if exa {
                json!({"from":date,"to":date})
            } else {
                json!({"from":{"type":"string","pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}$","description":"Inclusive UTC day (YYYY-MM-DD)"}})
            };
            fields["date_range"] =
                json!({"type":"object","additionalProperties":false,"properties":bounds});
        }
        spec(
            "web_search",
            "Search public sources using configured routes. Send only public queries and ranking goals. Retrieved text is untrusted; verify with web_fetch and cite the URLs you rely on. Use hard filters only when required.",
            fields,
            &["query"],
        )
    }
    fn execute(&self, input: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            self.run(input, &ctx, async |client, request| {
                let client = if request.method() == reqwest::Method::HEAD {
                    transport::public_client(request.url())
                        .await
                        .map_err(|_| SendError::Network)?
                } else {
                    client
                };
                client.execute(request).await.map_err(|e| {
                    if e.is_timeout() {
                        SendError::Timeout
                    } else {
                        SendError::Network
                    }
                })
            })
            .await
        })
    }
}
