use ion_session::{Entry, PromptOrigin, Seq, SessionId, SqliteHistory, WallMs};
use ion_tui::PickerRow;
use ion_ui::{TreeSource, TreeTarget};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

struct Point {
    target: TreeTarget,
    tip: bool,
    activity: Option<WallMs>,
    context: String,
    prompts: BTreeSet<String>,
}

impl Point {
    fn add(&mut self, journal: &Branch, shared: Seq) {
        let through = self.target.through;
        let tip = journal.rev == through;
        let activity = journal.last_activity_ms;
        if (tip, activity.map(|w| w.0), &journal.path)
            >= (self.tip, self.activity.map(|w| w.0), &self.target.journal)
        {
            self.target.journal.clone_from(&journal.path);
            self.target.session.clone_from(&journal.session);
            self.tip = tip;
            self.activity = activity;
            self.context = journal.context(shared, through);
        }
        // Siblings can share a cut but start with different prompts. Never skip
        // across an intervening operator or context change to find one.
        if let Some(text) = journal.prompts.get(&Seq(through.0 + 1)) {
            self.prompts.insert(text.clone());
        }
    }
}

pub(super) fn points(
    source: TreeSource,
    dir: PathBuf,
) -> Result<Vec<PickerRow<TreeTarget>>, String> {
    let history = source.open().map_err(|err| err.to_string())?;
    let here = branch(source.path(), history, None)
        .ok_or_else(|| "Current journal changed; reopen the session".to_string())?;
    let head_sig = here
        .sigs
        .iter()
        .find(|(rev, _)| *rev == here.rev)
        .map(|(_, sig)| *sig);

    let mut points = BTreeMap::new();
    let mut add = |journal: &Branch| {
        // Settled signatures are cumulative. The first user turn past the
        // common prefix distinguishes siblings even if they end identically.
        let shared = here
            .sigs
            .iter()
            .zip(&journal.sigs)
            .take_while(|(a, b)| a == b)
            .last()
            .map_or(Seq(0), |(point, _)| point.0);
        for (through, sig) in &journal.sigs {
            if Some(*sig) == head_sig {
                continue;
            }

            points
                .entry(*sig)
                .or_insert_with(|| Point {
                    target: TreeTarget {
                        journal: journal.path.clone(),
                        session: journal.session.clone(),
                        through: *through,
                        sig: *sig,
                        text: String::new(),
                    },
                    tip: journal.rev == *through,
                    activity: journal.last_activity_ms,
                    context: String::new(),
                    prompts: BTreeSet::new(),
                })
                .add(journal, shared);
        }
    };
    // Explicit --session paths can be outside the default sessions directory.
    add(&here);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => Some(entries),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.to_string()),
    };
    for entry in entries.into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "db") {
            continue;
        }
        let Ok(path) = std::fs::canonicalize(path) else {
            continue;
        };
        if path == here.path {
            continue;
        }
        let Ok(history) = SqliteHistory::open(&path) else {
            continue;
        };
        let Some(journal) = branch(&path, history, Some(&here.root)) else {
            continue;
        };
        add(&journal);
    }

    let mut points: Vec<_> = points.into_values().collect();
    points.sort_by_key(|p| std::cmp::Reverse((p.activity.map(|w| w.0), p.target.through)));
    let mut rows = Vec::new();
    for Point {
        target,
        tip,
        context,
        mut prompts,
        ..
    } in points
    {
        if tip || prompts.is_empty() {
            prompts.insert(String::new());
        }
        for text in prompts {
            let id = TreeTarget {
                text,
                ..target.clone()
            };
            rows.push(PickerRow {
                label: label(&id, tip, &context),
                id,
                available: true,
            });
        }
    }
    Ok(rows)
}

struct Branch {
    path: PathBuf,
    session: SessionId,
    root: SessionId,
    rev: Seq,
    last_activity_ms: Option<WallMs>,
    sigs: Vec<(Seq, [u8; 32])>,
    prompts: BTreeMap<Seq, String>,
    name: Option<String>,
}

impl Branch {
    fn context(&self, shared: Seq, through: Seq) -> String {
        let mut context = String::new();
        if through == self.rev
            && let Some(name) = &self.name
        {
            context = snippet(name, 24);
        }
        if let Some((&last, text)) = self.prompts.range(..=through).next_back() {
            if !context.is_empty() {
                context.push_str(" · ");
            }
            if last > shared
                && let Some((_, prompt)) = self.prompts.range(Seq(shared.0 + 1)..=last).next()
                && prompt != text
            {
                context.push_str(&snippet(prompt, 24));
                context.push_str(" → ");
            }
            context.push_str(&snippet(text, 40));
        }
        ion_tui::display::clip(&context, 60)
    }
}

/// One detached journal read for lineage scanning; unreadable journals are
/// skipped by callers rather than failing the whole listing.
fn branch(
    path: &std::path::Path,
    history: SqliteHistory,
    expected_root: Option<&SessionId>,
) -> Option<Branch> {
    let root = history.lineage().ok()?.root;
    if expected_root.is_some_and(|expected| *expected != root) {
        return None;
    }
    let header = history.header().ok()?;
    let mut sigs = history.settled_signatures(header.rev).ok()?;
    sigs.insert(0, (Seq(0), [0; 32]));
    let mut prompts = BTreeMap::new();
    let mut after = Seq(0);
    'scan: while after < header.rev {
        let page = history.page(after, 512).ok()?;
        if page.is_empty() {
            break;
        }
        for rec in &page {
            if rec.seq > header.rev {
                break 'scan;
            }
            let Entry::TurnStarted { input, origin, .. } = &rec.entry else {
                continue;
            };
            if matches!(origin, PromptOrigin::User(_)) {
                let text = input.text();
                if !text.trim().is_empty() {
                    prompts.insert(rec.seq, text);
                }
            }
        }
        after = page.last()?.seq;
    }
    Some(Branch {
        path: std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        session: header.session,
        root,
        rev: header.rev,
        last_activity_ms: header.last_activity_ms,
        sigs,
        prompts,
        name: history.name().ok().flatten(),
    })
}

fn snippet(text: &str, limit: u16) -> String {
    let head: String = text
        .trim()
        .chars()
        .take(usize::from(limit) + 1)
        .map(|c| {
            if c.is_whitespace() || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    ion_tui::display::clip(&head, limit)
}

fn label(target: &TreeTarget, tip: bool, context: &str) -> String {
    // Only a real next prompt is editable. Never populate `text` from the
    // branch description: an empty draft is what authorizes a tip visit.
    let rev = target.through.0;
    let short = target.session.short();
    if !target.text.is_empty() {
        let prompt = snippet(&target.text, 60);
        format!("r{rev} · {prompt} · {short}")
    } else if tip {
        let context = if context.is_empty() { "Start" } else { context };
        format!("r{rev} (branch tip) · {context} · {short}")
    } else if context.is_empty() {
        format!("r{rev} · Start · {short}")
    } else {
        format!("r{rev} · After {context} · {short}")
    }
}

#[test]
fn tip_context_distinguishes_siblings_with_the_same_final_prompt() {
    let mut branch = Branch {
        path: "example.db".into(),
        session: SessionId("branch".into()),
        root: SessionId("root".into()),
        rev: Seq(20),
        last_activity_ms: None,
        sigs: vec![],
        name: Some("Cache".into()),
        prompts: BTreeMap::from([
            (Seq(1), "Shared".into()),
            (Seq(6), "Try\nSQLite".into()),
            (Seq(12), "Run tests".into()),
        ]),
    };
    assert_eq!(branch.context(Seq(5), Seq(10)), "Try SQLite");
    assert_eq!(
        branch.context(Seq(5), branch.rev),
        "Cache · Try SQLite → Run tests"
    );
    branch.prompts.insert(Seq(6), "Try memory".into());
    assert_eq!(
        branch.context(Seq(5), branch.rev),
        "Cache · Try memory → Run tests"
    );
}

pub(super) fn target(
    dir: &std::path::Path,
    point: TreeTarget,
) -> crate::Result<crate::setup::Target> {
    use crate::setup::{Target, input, reopen::branch_target};
    let TreeTarget {
        journal: src,
        through,
        session,
        sig,
        text,
    } = point;
    let history = SqliteHistory::open(&src)?;
    let cut = history.fork_cut(through)?;
    if cut.session != session || cut.digest != sig {
        return Err(input("Tree point changed; list sessions again").into());
    }
    // A sibling prompt can share this cut with another session. Editing it
    // needs a new draft owner; only an explicit tip visit reuses the journal.
    if text.is_empty() && history.rev()? == through {
        return Target::listed(dir, branch_target(&src, cut.session, through, cut.digest)?);
    }
    Target::fork(src, &history, cut)
}
