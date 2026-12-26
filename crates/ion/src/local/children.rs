use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use ion_agent::ChildSession;
use ion_session::{OccurrenceId, SessionId, SqliteHistory};
use serde::Serialize;

use crate::Result;

#[derive(Serialize)]
struct Child {
    occurrence: OccurrenceId,
    child_id: SessionId,
    journal: PathBuf,
}

#[derive(Serialize)]
struct Listing {
    session: SessionId,
    children: Vec<Child>,
    skipped: usize,
}

impl Listing {
    fn scan(&mut self, dir: &Path) -> io::Result<()> {
        match fs::symlink_metadata(dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_dir() => {
                return Err(io::Error::other(
                    "child session directory must not be a symlink or file",
                ));
            }
            Ok(_) => {}
        }
        for file in fs::read_dir(dir)? {
            let journal = file?.path();
            if journal.extension().is_none_or(|ext| ext != "db") {
                continue;
            }
            // A busy or damaged sibling must not hide the readable children.
            let Ok((child_id, Some(origin))) = SqliteHistory::try_identity(&journal) else {
                self.skipped += 1;
                continue;
            };
            if origin.parent != self.session {
                continue;
            }
            if journal.file_stem() != Some(child_id.0.as_ref())
                || !uuid::Uuid::parse_str(&child_id.0).is_ok_and(|id| id.to_string() == child_id.0)
            {
                self.skipped += 1;
                continue;
            }
            self.children.push(Child {
                occurrence: origin.occurrence,
                child_id,
                journal,
            });
        }
        self.children
            .sort_unstable_by(|a, b| (a.occurrence, &a.child_id).cmp(&(b.occurrence, &b.child_id)));
        Ok(())
    }
}

pub(super) fn list(path: &Path, session: SessionId, delegated: bool, json: bool) -> Result<()> {
    let mut dir = std::path::absolute(path)?;
    dir.pop();
    // Nested sessions share the root's child store, not a store per level.
    if !delegated {
        dir.push(ChildSession::CHILDREN_DIR);
    } else if !dir.ends_with(ChildSession::CHILDREN_DIR) {
        return Err(
            io::Error::other("delegated journal is outside its child session directory").into(),
        );
    }
    let mut listing = Listing {
        session,
        children: Vec::new(),
        skipped: 0,
    };
    listing.scan(&dir)?;
    let mut out = io::stdout().lock();
    if json {
        return super::line(&mut out, &listing);
    }
    writeln!(
        out,
        "Direct children of {}: {}",
        listing.session.0.escape_debug(),
        listing.children.len()
    )?;
    for child in listing.children {
        writeln!(
            out,
            "  seq {}, idx {}  {}  {:?}",
            child.occurrence.seq.0, child.occurrence.idx, child.child_id.0, child.journal
        )?;
    }
    if listing.skipped > 0 {
        writeln!(
            out,
            "Incomplete scan: skipped {} unverified journal(s).",
            listing.skipped
        )?;
    }
    Ok(())
}
