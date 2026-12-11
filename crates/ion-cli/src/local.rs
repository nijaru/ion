use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

use ion_coding::{
    auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID},
    config::{CompactionSettings, Credential, IonHome, PROVIDERS, Provider, Route, UiSettings},
};
use ion_core::{Seq, SqliteHistory};
use ion_runtime::Policy;
use serde::Serialize;

use crate::{Result, args::RouteArgs, setup};

#[derive(Serialize)]
struct Model<'a, T> {
    #[serde(flatten)]
    item: &'a T,
    credential: Option<Credential>,
}

#[derive(Serialize)]
struct Models<'a> {
    providers: Vec<Model<'a, Provider>>,
    routes: Vec<Model<'a, Route>>,
    models: Vec<Model<'a, Route>>,
    codex_auth: AuthStatus,
}

pub fn models(json: bool) -> Result<()> {
    let home = IonHome::resolve()?;
    let cfg = home.load()?;
    let catalog: Vec<_> = cfg.catalog().collect();
    let list = Models {
        providers: PROVIDERS
            .iter()
            .map(|p| {
                Ok(Model {
                    item: p,
                    credential: home.provider_credential(p)?,
                })
            })
            .collect::<Result<_>>()?,
        routes: cfg
            .routes()
            .map(|r| {
                Ok(Model {
                    item: r,
                    credential: home.route_credential(r)?,
                })
            })
            .collect::<Result<_>>()?,
        models: catalog
            .iter()
            .map(|r| {
                Ok(Model {
                    item: r,
                    credential: home.route_credential(r)?,
                })
            })
            .collect::<Result<_>>()?,
        codex_auth: AuthStore::new(home).status(),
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
        for r in list.models {
            writeln!(
                out,
                "{}/{} ({:?})  {}",
                r.item.provider,
                r.item.model,
                r.item.wire,
                route_source(r.item, r.credential.as_ref(), &list.codex_auth)
            )?;
        }
    }
    Ok(out.flush()?)
}

pub fn activate(args: RouteArgs, context_window: Option<u64>, json: bool) -> Result<()> {
    let route = setup::set_route(&IonHome::resolve()?, args, context_window)?;
    let mut out = io::stdout().lock();
    if json {
        line(&mut out, &route)?;
    } else {
        writeln!(out, "Active route {}/{}", route.provider, route.model)?;
    }
    Ok(out.flush()?)
}

pub fn config(json: bool) -> Result<()> {
    #[derive(Serialize)]
    struct Report<'a> {
        path: &'a Path,
        saved: bool,
        active: Option<String>,
        compaction: CompactionSettings,
        ui: UiSettings,
        enabled_models: &'a [String],
    }
    let home = IonHome::resolve()?;
    let cfg = home.load()?;
    let path = home.path().join("config.json");
    let window = cfg
        .active
        .as_ref()
        .and_then(Route::effective_context_window);
    let report = Report {
        path: &path,
        saved: path.is_file(),
        active: cfg
            .active
            .as_ref()
            .map(|r| format!("{}/{}", r.provider, r.model)),
        compaction: CompactionSettings {
            hints: cfg.compaction.enabled && cfg.compaction.hints,
            context_window: window.or(cfg.compaction.context_window),
            ..cfg.compaction
        },
        ui: cfg.ui,
        enabled_models: &cfg.enabled_models,
    };
    let mut out = io::stdout().lock();
    if json {
        line(&mut out, &report)?;
    } else {
        writeln!(
            out,
            "Config {} ({})",
            path.display(),
            if report.saved { "saved" } else { "defaults" }
        )?;
        writeln!(
            out,
            "Active route: {}",
            report.active.as_deref().unwrap_or("none")
        )?;
        let c = report.compaction;
        writeln!(out, "Auto-compaction: {}", enabled(c.enabled))?;
        writeln!(out, "  Hints: {}", enabled(c.hints))?;
        writeln!(
            out,
            "  Context window: {}",
            c.context_window
                .map_or_else(|| "unknown".into(), |n| n.to_string())
        )?;
        writeln!(
            out,
            "  Reserve: {} tokens · Keep recent: {} tokens",
            c.reserve_tokens, c.keep_recent_tokens
        )?;
        writeln!(
            out,
            "  Summary route: {}",
            c.model.as_deref().unwrap_or("active route")
        )?;
        writeln!(
            out,
            "Model cycle: {}",
            if report.enabled_models.is_empty() {
                "all available".into()
            } else {
                report.enabled_models.join(", ")
            }
        )?;
        writeln!(out, "UI:")?;
        let ui = report.ui;
        for (label, on) in [
            ("Tool grouping", ui.group_tools),
            ("Inline edit diffs", ui.inline_diffs),
            ("Status: tokens", ui.show_tokens),
            ("Status: cache hit %", ui.show_cache_hit),
            ("Show thinking", ui.show_thinking),
            ("Fullscreen", ui.fullscreen),
        ] {
            writeln!(out, "  {label}: {}", if on { "on" } else { "off" })?;
        }
    }
    Ok(out.flush()?)
}

#[derive(Serialize)]
struct DoctorReport {
    active: Option<DoctorRoute>,
    credential: Option<Credential>,
    route_error: Option<String>,
    codex_auth: AuthStatus,
    session_dir: PathBuf,
    session_error: Option<String>,
}

#[derive(Serialize)]
struct DoctorRoute {
    provider: String,
    model: String,
}

pub fn doctor(model: Option<&str>, json: bool) -> Result<bool> {
    let home = IonHome::resolve()?;
    let cfg = home.load();
    let mut active = None;
    let mut credential = None;
    let route_error = (|| -> Result<()> {
        let cfg = cfg
            .as_ref()
            .map_err(|err| io::Error::other(err.to_string()))?;
        let route = setup::select(cfg, model)?;
        active = Some(DoctorRoute {
            provider: route.provider.clone(),
            model: route.model.clone(),
        });
        credential = home.route_credential(&route)?;
        setup::build_provider(&home, &route)?;
        Ok(())
    })()
    .err()
    .map(|err| err.to_string());
    let report = DoctorReport {
        active,
        credential,
        route_error,
        codex_auth: AuthStore::new(home.clone()).status(),
        session_dir: home.sessions(),
        session_error: home.check_session_dir().err().map(|err| err.to_string()),
    };
    let compaction = cfg.ok().map(|cfg| cfg.compaction);
    let mut out = io::stdout().lock();
    if json {
        #[derive(Serialize)]
        struct Report<'a> {
            #[serde(flatten)]
            report: &'a DoctorReport,
            compaction: Option<&'a CompactionSettings>,
            execution_policy: String,
        }
        line(
            &mut out,
            &Report {
                report: &report,
                compaction: compaction.as_ref(),
                execution_policy: format!("{:?}", Policy::default().permissions),
            },
        )?;
    } else {
        writeln!(out, "Offline headless preflight (no provider request)")?;
        doctor_text(&mut out, &report)?;
        writeln!(out, "execution policy: {}", Policy::default())?;
        if let Some(cfg) = compaction {
            writeln!(out, "auto compaction: {}", enabled(cfg.enabled))?;
            writeln!(out, "compaction hints: {}", enabled(cfg.hints))?;
            if let Some(model) = cfg.model {
                writeln!(out, "compaction model: {model}")?;
            }
        }
    }
    out.flush()?;
    Ok(report.route_error.is_none() && report.session_error.is_none())
}

fn enabled(on: bool) -> &'static str {
    if on { "enabled" } else { "disabled" }
}

fn doctor_text(out: &mut impl Write, report: &DoctorReport) -> io::Result<()> {
    if let Some(route) = &report.active {
        writeln!(
            out,
            "Active route {}/{}  {}",
            route.provider,
            route.model,
            if route.provider == CODEX_PROVIDER_ID {
                report.codex_auth.label()
            } else {
                source(report.credential.as_ref())
            }
        )?;
    }
    writeln!(
        out,
        "openai-codex subscription: {}",
        report.codex_auth.label()
    )?;
    if let Some(err) = &report.route_error {
        writeln!(out, "Route error: {err}")?;
    }
    write!(out, "Sessions {}", report.session_dir.display())?;
    match &report.session_error {
        Some(err) => writeln!(out, "  {err}"),
        None => writeln!(out, "  writable"),
    }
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

pub fn inspect(path: &Path, json: bool) -> Result<()> {
    let db = SqliteHistory::open(path)?;
    let head = db.head()?;
    let turns = head.next_turn.0.saturating_sub(1);
    let mut out = io::BufWriter::new(io::stdout().lock());
    if json {
        out.write_all(b"{\"session\":")?;
        serde_json::to_writer(&mut out, &head.session)?;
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
    }
    let mut seq = Seq(0);
    while seq < head.rev {
        let page = db.page(seq, 8)?;
        if page.first().is_none_or(|rec| rec.seq > head.rev) {
            return Err(io::Error::other("journal ended before the inspected revision").into());
        }
        for rec in page.iter().take_while(|rec| rec.seq <= head.rev) {
            if json {
                if seq.0 != 0 {
                    out.write_all(b",")?;
                }
                serde_json::to_writer(&mut out, rec)?;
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
