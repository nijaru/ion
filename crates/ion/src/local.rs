use std::{
    io::{self, Write},
    path::Path,
};

use ion_harness::{
    auth::{AuthStatus, CODEX_PROVIDER_ID},
    config::{
        CompactionSettings, Credential, IonHome, PROVIDERS, Provider, Route, SearchProvider,
        SearchSettings, UiSettings, WorktreeSettings,
    },
};
use ion_session::{Seq, SqliteHistory};
use serde::Serialize;

use crate::{Result, args::RouteArgs, setup};

mod children;

#[derive(Serialize)]
struct Model<'a, T> {
    #[serde(flatten)]
    item: &'a T,
    credential: Option<Credential>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum CatalogModel<'a> {
    Endpoint(Model<'a, Route>),
    Acp {
        backend: &'static str,
        provider: &'a str,
        model: &'a str,
        name: &'a str,
        model_option: Option<&'a str>,
        enabled_efforts: Option<&'a [ion_ai::Effort]>,
    },
}

#[derive(Serialize)]
struct Models<'a> {
    providers: Vec<Model<'a, Provider>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    acp_providers: Vec<&'a str>,
    routes: Vec<Model<'a, Route>>,
    models: Vec<CatalogModel<'a>>,
    codex_auth: AuthStatus,
}

pub async fn models(json: bool, refresh_acp: bool) -> Result<()> {
    let home = IonHome::resolve()?;
    let cfg = home.load()?;
    home.validate_endpoints(&cfg)?;
    let saved: Vec<_> = cfg.routes().collect();
    let catalog: Vec<_> = cfg.catalog().collect();
    let peers = setup::acp_catalogs(&home, &cfg, refresh_acp).await;
    let mut credentials = home.catalog_credentials()?;
    let mut models = Vec::new();
    for route in &catalog {
        models.push(CatalogModel::Endpoint(Model {
            item: route,
            credential: credentials.get(&route.provider, route.credential_env()),
        }));
    }
    for peer in &peers {
        models.extend(peer.routes().map(|r| CatalogModel::Acp {
            backend: "acp",
            provider: &r.provider.id,
            model: r.model,
            name: r.name,
            model_option: r.model_option,
            enabled_efforts: r.enabled_efforts,
        }));
    }
    let list = Models {
        acp_providers: peers.iter().map(|p| p.provider.id.as_str()).collect(),
        providers: PROVIDERS
            .iter()
            .map(|p| Model {
                item: p,
                credential: credentials.get(p.id, p.api_key_env),
            })
            .collect(),
        routes: saved
            .iter()
            .map(|r| Model {
                item: r,
                credential: credentials.get(&r.provider, r.credential_env()),
            })
            .collect(),
        models,
        codex_auth: credentials.codex,
    };
    let mut out = io::stdout().lock();
    if json {
        line(&mut out, &list)?;
    } else {
        for p in list.providers {
            let (kind, auth) = if p.item.is_subscription() {
                ("subscription", list.codex_auth.label())
            } else {
                ("built-in", source(p.credential.as_ref()))
            };
            writeln!(out, "{} ({kind}, {:?})  {auth}", p.item.id, p.item.wire)?;
        }
        for peer in list.acp_providers {
            writeln!(out, "{peer} (ACP, discovery only)")?;
        }
        for row in list.models {
            match row {
                CatalogModel::Endpoint(r) => writeln!(
                    out,
                    "{}/{} ({:?})  {}",
                    r.item.provider,
                    r.item.model,
                    r.item.wire,
                    route_source(r.item, r.credential.as_ref(), &list.codex_auth)
                )?,
                CatalogModel::Acp {
                    provider,
                    model,
                    enabled_efforts,
                    ..
                } => {
                    write!(out, "{provider}/{model} (ACP)")?;
                    for level in enabled_efforts.unwrap_or_default() {
                        write!(out, " {}", level.label())?;
                    }
                    writeln!(out)?;
                }
            }
        }
    }
    Ok(out.flush()?)
}

pub fn activate(args: RouteArgs, context_window: Option<u64>, json: bool) -> Result<()> {
    let home = IonHome::resolve()?;
    let id = format!("{}/{}", args.provider, args.model);
    let route = setup::set_route(&home, args, context_window)?;
    let mut out = io::stdout().lock();
    if json {
        line(&mut out, &route)?;
    } else {
        writeln!(out, "Active model: {id}")?;
    }
    Ok(out.flush()?)
}

pub fn access(mode: Option<ion_harness::Access>, json: bool) -> Result<()> {
    let home = IonHome::resolve()?;
    let access = if let Some(mode) = mode {
        mode.sandbox()?;
        home.update_config::<_, ion_harness::config::ConfigError>(|cfg| {
            cfg.access = mode;
            Ok(mode)
        })?
    } else {
        home.load()?.access
    };
    let mut out = io::stdout().lock();
    if json {
        line(&mut out, &serde_json::json!({"access":access}))?;
    } else {
        let label = if mode.is_some() {
            "Saved for future launches"
        } else {
            "Default access"
        };
        writeln!(out, "{label}: {}", access.summary())?;
        if mode.is_none() {
            writeln!(
                out,
                "Set with: ion access <full-access|workspace-write|read-only>"
            )?;
        }
    }
    Ok(())
}

pub fn config(json: bool) -> Result<()> {
    // Filter fields separately: an unterminated OSC in a path must not hide
    // the rest of the report. Each value occupies a single display line.
    fn field(value: &str) -> String {
        crate::terminal_text::Filter::default()
            .strip(value)
            .replace(['\n', '\t'], " ")
    }

    fn fields(values: &[String]) -> String {
        values
            .iter()
            .map(|s| field(s))
            .collect::<Vec<_>>()
            .join(", ")
    }

    #[derive(Serialize)]
    struct SearchResolution<'a> {
        provider: Option<SearchProvider>,
        status: &'a str,
    }
    #[derive(Serialize)]
    struct Effective<'a> {
        search: Vec<SearchResolution<'a>>,
        context_window: Option<u64>,
        context_window_source: &'static str,
        tools: Vec<String>,
    }
    #[derive(Serialize)]
    struct Report<'a> {
        path: &'a Path,
        saved: bool,
        active: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        route_error: Option<String>,
        cache_retention: ion_ai::CacheRetention,
        compaction: CompactionSettings,
        search: &'a SearchSettings,
        effective: Effective<'a>,
        ui: UiSettings,
        worktree: WorktreeSettings,
        enabled_models: &'a [String],
        default_tools: &'a [String],
        access: ion_harness::Access,
        subagents: bool,
        agent_compaction: bool,
    }
    let home = IonHome::resolve()?;
    let cfg = home.load()?;
    let path = home.path().join("config.json");
    let tools = cfg.effective_tools()?;
    let active = cfg.active();
    let route = active.as_ref();
    let (context_window, context_window_source) = if route.is_some_and(|r| r.validate().is_err()) {
        (None, "unknown")
    } else if let Some(n) = route.and_then(Route::effective_context_window) {
        (
            Some(n),
            if route.is_some_and(|r| r.context_window.is_some()) {
                "route"
            } else if route.is_some_and(|r| r.reported_context_window.is_some()) {
                "discovery"
            } else {
                "catalog"
            },
        )
    } else if let Some(n) = cfg.compaction.context_window.filter(|&n| n > 0) {
        (Some(n), "config")
    } else {
        (None, "unknown")
    };
    let search = ion_harness::SearchStatus::configured(&home, &cfg);
    let report = Report {
        path: &path,
        saved: path.is_file(),
        route_error: home
            .validate_endpoints(&cfg)
            .err()
            .map(|err| err.to_string()),
        active: cfg.default_model.or(cfg.last_model),
        compaction: cfg.compaction,
        subagents: tools.iter().any(|name| name == "subagent"),
        agent_compaction: tools.iter().any(|name| name == "compact"),
        search: &cfg.search,
        effective: Effective {
            search: cfg
                .search
                .providers()
                .iter()
                .map(|route| SearchResolution {
                    provider: search.resolved(route),
                    status: search.availability(route),
                })
                .collect(),
            context_window,
            context_window_source,
            tools,
        },
        cache_retention: cfg.cache_retention,
        ui: cfg.ui,
        worktree: cfg.worktree,
        enabled_models: &cfg.enabled_models,
        default_tools: &cfg.default_tools,
        access: cfg.access,
    };
    let mut out = io::stdout().lock();
    if json {
        line(&mut out, &report)?;
    } else {
        writeln!(
            out,
            "Config {} ({})",
            field(&path.to_string_lossy()),
            if report.saved { "saved" } else { "defaults" }
        )?;
        writeln!(
            out,
            "Active model: {}",
            field(report.active.as_deref().unwrap_or("none"))
        )?;
        if let Some(err) = report.route_error {
            writeln!(out, "Model configuration error: {}", field(&err))?;
        }
        let retention = match report.cache_retention {
            ion_ai::CacheRetention::None => "none",
            ion_ai::CacheRetention::Short => "short",
            ion_ai::CacheRetention::Long => "long",
        };
        writeln!(out, "Cache retention: {retention}")?;
        writeln!(out, "Default access: {}", report.access.summary())?;
        writeln!(out, "Worktree: {}", enabled(report.worktree.enabled))?;
        if let Some(dir) = report.worktree.dir {
            writeln!(out, "  Directory: {}", field(&dir.to_string_lossy()))?;
        }
        let c = report.compaction;
        writeln!(out, "Selected tools: {}", fields(&report.effective.tools))?;
        writeln!(out, "Search providers: {}", field(&search.chain()))?;
        writeln!(out, "Subagents: {}", enabled(report.subagents))?;
        writeln!(
            out,
            "Agent compaction: {}",
            enabled(report.agent_compaction)
        )?;
        writeln!(out, "Auto-compaction: {}", enabled(c.enabled))?;
        writeln!(out, "  Hints: {}", enabled(c.hints))?;
        writeln!(
            out,
            "  Context window: {} ({})",
            report
                .effective
                .context_window
                .map_or_else(|| "unknown".into(), |n| n.to_string()),
            report.effective.context_window_source
        )?;
        writeln!(
            out,
            "  Saved context window: {}",
            c.context_window
                .map_or_else(|| "unset".into(), |n| n.to_string())
        )?;
        writeln!(
            out,
            "  Reserve: {} tokens · Keep recent: {} tokens",
            c.reserve_tokens, c.keep_recent_tokens
        )?;
        writeln!(
            out,
            "  Summary model: {}",
            field(c.model.as_deref().unwrap_or("active model"))
        )?;
        writeln!(
            out,
            "Model cycle: {}",
            if report.enabled_models.is_empty() {
                "all available".into()
            } else {
                fields(report.enabled_models)
            }
        )?;
        writeln!(
            out,
            "Default tools: {}",
            if report.default_tools.is_empty() {
                "stock".into()
            } else {
                fields(report.default_tools)
            }
        )?;
        writeln!(out, "UI:")?;
        let ui = report.ui;
        for (label, on) in [
            ("Group tool calls", ui.group_tools),
            ("Inline diffs", ui.inline_diffs),
            ("Input history", ui.input_history),
            ("Show tokens", ui.show_tokens),
            ("Cache hit rate", ui.show_cache_hit),
            ("TTFT", ui.show_ttft),
            ("Throughput", ui.show_tps),
            ("Show thinking", ui.show_thinking),
            ("Fullscreen", ui.fullscreen),
        ] {
            writeln!(out, "  {label}: {}", if on { "on" } else { "off" })?;
        }
    }
    Ok(out.flush()?)
}

fn enabled(on: bool) -> &'static str {
    if on { "enabled" } else { "disabled" }
}

fn route_source(route: &Route, credential: Option<&Credential>, codex: &AuthStatus) -> String {
    if route.provider == CODEX_PROVIDER_ID {
        codex.label()
    } else {
        source(credential)
    }
}

fn source(credential: Option<&Credential>) -> String {
    credential.map_or_else(|| "no API key required".into(), credential_label)
}

pub(crate) fn credential_label(c: &Credential) -> String {
    if c.present {
        format!("{} (set)", c.env)
    } else if c.saved {
        "saved in auth.json".into()
    } else {
        format!("{} (missing)", c.env)
    }
}

pub fn inspect(path: &Path, children: bool, json: bool) -> Result<()> {
    let explicit = path.to_str().is_some_and(|p| p.starts_with("id:"));
    let resolved = if explicit || !path.try_exists()? {
        setup::resolve_inspect_arg(&IonHome::resolve()?, path)?
    } else {
        None
    };
    let path = resolved.as_ref().map_or(path, |(p, _)| p.as_path());
    let verify = |session: &ion_session::SessionId| {
        if resolved.as_ref().is_some_and(|(_, id)| id != session) {
            return Err(io::Error::other("session changed during ID lookup; retry"));
        }
        Ok(())
    };
    if children {
        let (session, origin) = SqliteHistory::try_identity(path)?;
        verify(&session)?;
        return children::list(path, session, origin.is_some(), json);
    }
    let db = SqliteHistory::open(path)?;
    let state = db.reopen_state()?;
    let head = state.head;
    verify(&head.session)?;
    let turns = head.next_turn.0.saturating_sub(1);
    let name = db.name()?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    if json {
        out.write_all(b"{\"session\":")?;
        serde_json::to_writer(&mut out, &head.session)?;
        out.write_all(b",\"name\":")?;
        serde_json::to_writer(&mut out, &name)?;
        out.write_all(b",\"workspace\":")?;
        serde_json::to_writer(&mut out, &state.workspace)?;
        out.write_all(b",\"model\":")?;
        serde_json::to_writer(&mut out, &state.model)?;
        out.write_all(b",\"delegation\":")?;
        serde_json::to_writer(&mut out, &state.delegation)?;
        write!(
            out,
            ",\"rev\":{},\"turns\":{turns},\"entries\":[",
            head.rev.0
        )?;
    } else {
        writeln!(
            out,
            "Session {}  rev {}  turns {turns}",
            head.session.0, head.rev.0
        )?;
        if let Some(name) = name {
            writeln!(out, "Name: {name}")?;
        }
        if let Some(workspace) = state.workspace {
            writeln!(
                out,
                "Workspace: {}",
                crate::terminal_text::Filter::default().strip(&workspace)
            )?;
        }
        if let Some(model) = state.model {
            writeln!(out, "Model: {}/{}", model.provider.0, model.model.0)?;
        }
        if let Some(delegation) = state.delegation {
            writeln!(
                out,
                "Delegated from: {} (seq {}, idx {})",
                delegation.parent.0, delegation.occurrence.seq.0, delegation.occurrence.idx
            )?;
        }
        writeln!(
            out,
            "State: {}",
            if head.active.is_some() {
                "unfinished turn"
            } else {
                "settled"
            }
        )?;
    }
    let mut seq = Seq(0);
    while seq < head.rev {
        let page = db.page(seq, 8)?;
        if page.first().is_none_or(|rec| rec.seq > head.rev) {
            return Err(io::Error::other("journal ended before the inspected revision").into());
        }
        for rec in page.into_iter().take_while(|rec| rec.seq <= head.rev) {
            if json {
                if seq.0 != 0 {
                    out.write_all(b",")?;
                }
                serde_json::to_writer(&mut out, &rec)?;
            } else {
                write!(out, "{}  ", rec.seq.0)?;
                line(&mut out, &rec.entry)?;
            }
            seq = rec.seq;
        }
    }
    if json {
        out.write_all(b"]}\n")?;
    }
    Ok(out.flush()?)
}

fn line(out: &mut impl Write, val: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, val)?;
    Ok(out.write_all(b"\n")?)
}
