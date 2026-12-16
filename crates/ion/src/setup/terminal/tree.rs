use ion::{TreeSource, TreeTarget};
use ion_session::{
    Entry, PromptOrigin, Seq, SessionId, SqliteHistory, WallMs,
    sqlite::{Lineage, SessionHeader},
};
use ion_tui::PickerRow;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

struct Point {
    target: TreeTarget,
    tip: bool,
    activity: Option<WallMs>,
    prompts: BTreeSet<String>,
}

impl Point {
    fn add(&mut self, journal: &Branch) {
        let through = self.target.through;
        let tip = journal.rev == through;
        let activity = journal.last_activity_ms;
        if (tip, activity.map(|w| w.0), &journal.path)
            > (self.tip, self.activity.map(|w| w.0), &self.target.journal)
        {
            self.target.journal.clone_from(&journal.path);
            self.target.session.clone_from(&journal.session);
            self.tip = tip;
            self.activity = activity;
        }
        // Siblings can share a cut but start with different prompts. Never skip
        // across an intervening operator or context change to find one.
        if let Some(text) = journal.prompts.get(&Seq(through.0 + 1))
            && !text.trim().is_empty()
        {
            self.prompts.insert(text.clone());
        }
    }
}

pub(super) fn points(
    source: TreeSource,
    dir: PathBuf,
) -> Result<Vec<PickerRow<TreeTarget>>, String> {
    let history = source.open().map_err(|err| err.to_string())?;
    let here = branch(source.path(), history, |_, _| true)
        .ok_or_else(|| "Current journal changed; reopen the session".to_string())?;
    let current_sigs: BTreeSet<[u8; 32]> = here.sigs.iter().map(|(_, sig)| *sig).collect();
    let head_sig = here
        .sigs
        .iter()
        .find(|(rev, _)| *rev == here.rev)
        .map(|(_, sig)| *sig);

    let mut points = BTreeMap::new();
    let mut add = |journal: &Branch| {
        let same_root = journal.lineage.root == here.lineage.root;
        if !same_root
            && !journal
                .sigs
                .iter()
                .any(|(rev, sig)| *rev != Seq(0) && current_sigs.contains(sig))
        {
            return;
        }
        for (through, sig) in &journal.sigs {
            if Some(*sig) == head_sig || (!same_root && *through == Seq(0)) {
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
                    prompts: BTreeSet::new(),
                })
                .add(journal);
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
        let Some(journal) = branch(&path, history, |header, lineage| {
            lineage.root == here.lineage.root
                || (lineage.legacy && here.lineage.legacy && header.workspace == here.workspace)
        }) else {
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
                label: label(&id, tip),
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
    lineage: Lineage,
    rev: Seq,
    workspace: Option<String>,
    last_activity_ms: Option<WallMs>,
    sigs: Vec<(Seq, [u8; 32])>,
    prompts: BTreeMap<Seq, String>,
}

/// One detached journal read for lineage scanning; unreadable journals are
/// skipped by callers rather than failing the whole listing.
fn branch(
    path: &std::path::Path,
    history: SqliteHistory,
    related: impl FnOnce(&SessionHeader, &Lineage) -> bool,
) -> Option<Branch> {
    let header = history.header().ok()?;
    let lineage = history.lineage().ok()?;
    if !related(&header, &lineage) {
        return None;
    }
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
            if *origin == PromptOrigin::User {
                prompts.insert(rec.seq, input.text());
            }
        }
        after = page.last()?.seq;
    }
    Some(Branch {
        path: std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        session: header.session,
        lineage,
        rev: header.rev,
        workspace: header.workspace,
        last_activity_ms: header.last_activity_ms,
        sigs,
        prompts,
    })
}

fn label(target: &TreeTarget, tip: bool) -> String {
    let short: String = target
        .session
        .0
        .rsplit('-')
        .next()
        .unwrap_or_default()
        .chars()
        .take(8)
        .collect();
    let head = target
        .text
        .trim_start()
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(60)
        .collect::<String>();
    if !head.is_empty() {
        format!("{short} · {head}")
    } else if tip {
        format!("{short} · (branch tip)")
    } else {
        format!("{short} · (revision {})", target.through.0)
    }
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
        ..
    } = point;
    let history = SqliteHistory::open(&src)?;
    let cut = history.fork_cut(through)?;
    if cut.session != session || cut.digest != sig {
        return Err(input("Tree point changed; list sessions again").into());
    }
    // The picker already prefers an existing journal at this cut.
    if history.rev()? == through {
        return Target::listed(dir, branch_target(&src, cut.session, through)?);
    }
    Target::fork(src, &history, cut)
}
