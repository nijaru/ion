use super::*;
use crate::journal::input_hash;
use crate::sqlite::FORK_PENDING;
use std::collections::HashSet;

pub(in crate::sqlite) fn verified_head(
    db: &Connection,
    visit: impl FnMut(Record),
) -> Result<JournalHead, JournalError> {
    let tx = db.unchecked_transaction().map_err(sqlite)?;
    verified_cut(&tx, visit)
}

pub(in crate::sqlite) fn verified_cut(
    db: &Connection,
    visit: impl FnMut(Record),
) -> Result<JournalHead, JournalError> {
    fold(db, None, visit)
}

pub(in crate::sqlite) enum ForkState {
    Published(JournalHead),
    Pending,
}

/// Classifies a fork destination after a failed publication attempt:
/// fully published for `cut`, still at the pending format, or neither
/// (ambiguous state the caller must preserve for inspection).
pub(in crate::sqlite) fn fork_state(
    db: &Connection,
    session: &SessionId,
    cut: &ForkCut,
) -> Result<ForkState, JournalError> {
    // Read raw session/format first: `meta` rejects the pending format.
    let (id, format): (String, i64) = db
        .query_row(
            "SELECT session_id, format_version FROM meta WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(sqlite)?;
    if SessionId(id) != *session {
        return Err(storage("fork destination session does not match"));
    }
    if format == FORK_PENDING {
        let pristine: bool = db
            .query_row(
                "SELECT last_turn = 0 AND last_activity_ms IS NULL AND root_workspace IS NULL
                AND NOT EXISTS (SELECT 1 FROM fork_origin)
                AND NOT EXISTS (SELECT 1 FROM delegation_origin)
                AND NOT EXISTS (SELECT 1 FROM entries)
                AND NOT EXISTS (SELECT 1 FROM artifacts)
                AND NOT EXISTS (SELECT 1 FROM artifact_chunks)
             FROM meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .map_err(sqlite)?;
        if !pristine {
            return Err(storage("pending fork contains unexpected data"));
        }
        return Ok(ForkState::Pending);
    }
    let meta = meta(db)?;
    if lineage(db, &meta)?.parent.as_ref() != Some(cut) {
        return Err(storage("fork destination is neither published nor pending"));
    }
    Ok(ForkState::Published(fold(db, None, |_| {})?))
}

/// Verifies a settled prefix of the journal on the same terms as
/// `verified_cut`, without requiring whole-journal meta to match the cut.
pub(in crate::sqlite) fn verified_through(
    db: &Connection,
    through: Seq,
) -> Result<JournalHead, JournalError> {
    fold(db, Some(through), |_| {})
}

fn fold(
    db: &Connection,
    through: Option<Seq>,
    mut visit: impl FnMut(Record),
) -> Result<JournalHead, JournalError> {
    if db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'trigger' LIMIT 1",
            [],
            |_| Ok(()),
        )
        .optional()
        .map_err(sqlite)?
        .is_some()
    {
        return Err(storage("journal contains a trigger"));
    }
    for (table, index, cols) in [
        ("entries", "entries_turn_kind", "turn,kind"),
        ("entries", "sqlite_autoindex_entries_1", "req_key"),
        ("artifacts", "sqlite_autoindex_artifacts_1", "id"),
        (
            "artifact_chunks",
            "sqlite_autoindex_artifact_chunks_1",
            "artifact_id,chunk_idx",
        ),
    ] {
        let valid: bool = db.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_index_list(?1) WHERE name = ?2 AND partial = 0)
             AND (SELECT group_concat(name) FROM (SELECT name FROM pragma_index_info(?2) ORDER BY seqno)) = ?3",
            params![table, index, cols], |row| row.get(0),
        ).map_err(sqlite)?;
        if !valid {
            return Err(storage(format!("missing or invalid journal index {index}")));
        }
    }
    let meta = meta(db)?;
    let parent = lineage(db, &meta)?.parent;
    let delegation = delegation(db, &meta.session)?;
    if let (Some(prefix), Some(origin)) = (&parent, &delegation)
        && (prefix.session != origin.parent || prefix.through >= origin.occurrence.seq)
    {
        return Err(storage("delegation must follow a fork of the same parent"));
    }
    let inherited = parent.as_ref().map_or(Seq(0), |p| p.through);
    if let Some(p) = &parent
        && (p.session == meta.session
            || p.root == meta.session
            || p.through > rev(db)?
            || prefix_digest(db, p.through)? != p.digest)
    {
        return Err(storage("invalid fork provenance"));
    }
    let mut head = JournalHead::empty(meta.session);
    let mut digest = [0; 32];
    let mut spans: HashSet<ArtifactId> = HashSet::new();
    let mut stmt = db
        .prepare(match through {
            Some(_) => "SELECT seq, body, kind, turn, req_key, input_hash FROM entries WHERE seq <= ?1 ORDER BY seq",
            None => "SELECT seq, body, kind, turn, req_key, input_hash FROM entries ORDER BY seq",
        })
        .map_err(sqlite)?;
    let mut rows = match through {
        Some(through) => stmt.query([int(through.0)?]).map_err(sqlite)?,
        None => stmt.query([]).map_err(sqlite)?,
    };
    while let Some(row) = rows.next().map_err(sqlite)? {
        let rec = record(row)?;
        let kind: String = row.get(2).map_err(sqlite)?;
        let body = row.get_ref(1).map_err(sqlite)?.as_blob().map_err(storage)?;
        digest = extend(digest, rec.seq, &kind, body);
        let turn: Option<i64> = row.get(3).map_err(sqlite)?;
        let key: Option<String> = row.get(4).map_err(sqlite)?;
        let hash: Option<[u8; 32]> = row.get(5).map_err(sqlite)?;
        let expected = if rec.seq <= inherited {
            None
        } else {
            rec.entry
                .admission()
                .map(|(key, kind, input, _)| (key.0.as_str(), input_hash(kind, input)))
        };
        if kind != rec.entry.kind()
            || turn.map(uint).transpose()?.map(TurnId) != rec.entry.turn()
            || key.as_deref() != expected.map(|(key, _)| key)
            || hash != expected.map(|(_, hash)| hash)
        {
            return Err(storage("journal row metadata does not match its entry"));
        }
        if let Some(span) = rec.entry.artifact() {
            if artifact::metadata(db, &span.id)?.as_ref() != Some(span) {
                return Err(storage(
                    "journal references a missing or mismatched artifact",
                ));
            }
            // Chunk content is part of custody: verify each distinct span
            // once (index, length, and digest) rather than trusting metadata.
            if spans.insert(span.id.clone()) {
                artifact::verify(db, span)?;
            }
        }
        apply_entry(&mut head, &rec, |seq| boundary(db, seq))?;
        if rec.seq == inherited {
            if head.active.is_some() {
                return Err(storage("fork provenance does not end at a settled cut"));
            }
            // The immutable source prefix is intact, but its Code Mode scratchpad
            // is not the delegated worker's mutable execution state.
            if delegation.is_some() {
                head.scratch = Default::default();
            }
        }
        visit(rec);
    }
    validate_cut(&head)?;
    if through.is_none() && lineage::cached(db, head.rev)?.is_some_and(|saved| saved != digest) {
        return Err(storage("journal tip does not match its entries"));
    }
    match through {
        Some(through) if head.rev == through => Ok(head),
        Some(through) => Err(storage(format!(
            "journal prefix ends at {:?}, expected {through:?}",
            head.rev
        ))),
        None => {
            if head.next_turn.0 - 1 != uint(meta.last_turn)?
                || head.last_activity_ms != meta.last_activity_ms
            {
                return Err(storage("journal meta does not match the committed entries"));
            }
            Ok(head)
        }
    }
}
