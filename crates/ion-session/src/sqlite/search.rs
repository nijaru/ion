use std::sync::atomic::{AtomicBool, Ordering};

use ion_ai::Message;

use super::SqliteHistory;
use crate::transcript::search_case;
use crate::{Entry, JournalError, Seq};

/// Encoded journal bytes per search page, rounded up to a whole record.
pub const PAGE_BUDGET: usize = 256 * 1024;

const MAX_HITS: usize = 4096;

/// Bounded, cancellable substring scan over a detached journal snapshot.
/// Reads only through the read-only connection: it never takes the writer
/// lease, so an open search cannot block `session.close()` or a writer handoff.
pub struct SearchQuery<'a> {
    /// Literal substring after Unicode lowercasing, with both sigma forms equivalent.
    pub text: &'a str,
    /// Exclusive resume point; `Seq(0)` starts from the beginning.
    pub after: Seq,
    /// Inclusive revision visible to the caller.
    pub through: Seq,
    /// Stop after the record that reaches this many encoded bytes. Even a
    /// zero budget scans one record unless cancelled.
    pub budget: usize,
    /// Checked between records. A cancelled or budget-stopped scan resumes
    /// from `SearchPage::next` instead of being lost.
    pub cancel: &'a AtomicBool,
}

pub struct SearchPage {
    /// First match per matching record, in journal order.
    pub hits: Vec<Seq>,
    /// Resume cursor; `None` once the requested range is fully scanned.
    pub next: Option<Seq>,
}

impl SqliteHistory {
    /// Bounded, cancellable substring search over the detached snapshot.
    pub fn search(&self, q: &SearchQuery<'_>) -> Result<SearchPage, JournalError> {
        let mut hits = Vec::new();
        if q.text.is_empty() {
            return Ok(SearchPage { hits, next: None });
        }
        let query: String = q.text.chars().flat_map(search_case).collect();
        // One statement pins the snapshot. Decode only the current record:
        // even an empty preview can carry a large image or authority payload.
        let db = self.snapshot()?;
        let mut stmt = db
            .prepare_cached(
                "SELECT seq, body FROM entries WHERE seq > ?1 AND seq <= ?2 ORDER BY seq",
            )
            .map_err(super::sqlite)?;
        let bound = |seq: Seq| i64::try_from(seq.0).unwrap_or(i64::MAX);
        let mut rows = stmt
            .query([bound(q.after), bound(q.through)])
            .map_err(super::sqlite)?;
        let mut remaining = q.budget.max(1);
        let mut after = q.after;
        while let Some(row) = rows.next().map_err(super::sqlite)? {
            if q.cancel.load(Ordering::Relaxed) || remaining == 0 || hits.len() >= MAX_HITS {
                return Ok(SearchPage {
                    hits,
                    next: Some(after),
                });
            }
            let bytes = row
                .get_ref(1)
                .map_err(super::sqlite)?
                .as_blob()
                .map_err(super::storage)?
                .len();
            remaining = remaining.saturating_sub(bytes);
            let rec = super::read::record(row)?.into_public();
            let mut text = String::new();
            texts(&rec.entry, &mut text);
            if contains(text, &query) {
                hits.push(rec.seq);
            }
            after = rec.seq;
        }
        Ok(SearchPage { hits, next: None })
    }
}

fn contains(mut text: String, query: &str) -> bool {
    if text.is_ascii() {
        text.make_ascii_lowercase();
        text.contains(query)
    } else {
        text.chars()
            .flat_map(search_case)
            .collect::<String>()
            .contains(query)
    }
}

/// Human-visible text of an entry: message content, tool intents, observed
/// output, and compaction summaries. Structural metadata (ids, hashes,
/// usage) is deliberately not searched.
fn texts(entry: &Entry, out: &mut String) {
    match entry {
        Entry::TurnStarted { input, .. }
        | Entry::SteerAdmitted { input, .. }
        | Entry::AgentMessage { input, .. }
        | Entry::AgentReport { input, .. } => message(input, out),
        Entry::AssistantCommitted { msg, .. } => message(msg, out),
        Entry::OperatorStarted { call, facts, .. } => {
            out.push_str(&crate::ToolFacts::operator_label(call, facts.as_deref()))
        }
        Entry::ToolIntent { tool, args, .. } | Entry::ChildToolIntent { tool, args, .. } => {
            out.push_str(tool);
            out.push(' ');
            strings(args, out);
        }
        Entry::ToolResult { model_view, .. } | Entry::ChildToolObserved { model_view, .. } => {
            out.push_str(model_view)
        }
        Entry::Compaction { pinned, .. } => {
            entry.append_checkpoint(out);
            for text in pinned {
                out.push('\n');
                out.push_str(text);
            }
        }
        _ => {}
    }
}

fn message(msg: &Message, out: &mut String) {
    for text in msg.parts.iter().filter_map(|part| part.text()) {
        out.push_str(text);
        out.push('\n');
    }
}

fn strings(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::String(s) => {
            out.push_str(s);
            out.push(' ');
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
        serde_json::Value::Object(map) => map.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ion_ai::{ContentPart, Message, Role};
    use rusqlite::params;

    use super::*;
    use crate::{Journal, SessionId, SqliteJournal, TurnId};

    struct Temp(tempfile::TempDir);

    fn result_entry(seq: u64, view: &str) -> Entry {
        Entry::ToolResult {
            evidence: Default::default(),
            turn: TurnId(1),
            occ: crate::OccurrenceId {
                seq: Seq(seq.saturating_sub(1)),
                idx: 0,
            },
            call_id: seq.to_string(),
            tool: "bash".into(),
            status: crate::ToolStatus::Ok,
            model_view: view.into(),
            artifact: None,
            compact: None,
            scratch: None,
            images: Vec::new(),
        }
    }

    /// Direct row inserts keep the fixture focused on the read path; the
    /// search scan never folds the journal head.
    fn insert_result(db: &SqliteJournal, seq: u64, view: &str) {
        let entry = result_entry(seq, view);
        db.db
            .execute(
                "INSERT INTO entries (seq, kind, turn, req_key, input_hash, body)
                 VALUES (?1, ?2, ?3, NULL, NULL, ?4)",
                params![
                    i64::try_from(seq).unwrap(),
                    entry.kind(),
                    i64::try_from(entry.turn().unwrap().0).unwrap(),
                    serde_json::to_vec(&entry).unwrap()
                ],
            )
            .unwrap();
    }

    fn fixture(records: &[(u64, &str)]) -> (Temp, std::path::PathBuf) {
        let temp = Temp(tempfile::tempdir().unwrap());
        let path = temp.0.path().join("session.db");
        let db = SqliteJournal::open_new(&path, SessionId("search".into())).unwrap();
        for (seq, view) in records {
            insert_result(&db, *seq, view);
        }
        (temp, path)
    }

    fn query<'a>(
        text: &'a str,
        after: Seq,
        budget: usize,
        cancel: &'a AtomicBool,
    ) -> SearchQuery<'a> {
        SearchQuery {
            text,
            after,
            through: Seq(u64::MAX),
            budget,
            cancel,
        }
    }

    #[test]
    fn unicode_search_preserves_literal_record_boundaries() {
        let (_t, path) = fixture(&[(1, "RÉSUMÉ ΟΣ"), (2, "résumé"), (3, "ΟΣ")]);
        let h = SqliteHistory::open(&path).unwrap();
        let cancel = AtomicBool::new(false);
        for text in ["résumé ος", "RÉSUMÉ οσ"] {
            let page = h
                .search(&query(text, Seq(0), PAGE_BUDGET, &cancel))
                .unwrap();
            assert_eq!(page.hits, [Seq(1)]);
        }
    }

    #[test]
    fn empty_query_completes_without_hits() {
        let (_t, path) = fixture(&[(1, "needle here")]);
        let h = SqliteHistory::open(&path).unwrap();
        let cancel = AtomicBool::new(false);
        let page = h.search(&query("", Seq(0), PAGE_BUDGET, &cancel)).unwrap();
        assert!(page.next.is_none() && page.hits.is_empty());
    }

    #[test]
    fn scan_stops_at_the_visible_revision() {
        let rows: Vec<_> = (1..=65).map(|seq| (seq, "match")).collect();
        let (_t, path) = fixture(&rows);
        let h = SqliteHistory::open(&path).unwrap();
        let cancel = AtomicBool::new(false);
        let mut request = query("match", Seq(0), PAGE_BUDGET, &cancel);
        request.through = Seq(64);
        let page = h.search(&request).unwrap();
        assert!(page.next.is_none());
        assert_eq!(
            page.hits,
            rows[..64]
                .iter()
                .map(|&(seq, _)| Seq(seq))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn zero_budget_advances_one_record_at_a_time() {
        let (_t, path) = fixture(&[(1, "other"), (2, "needle")]);
        let h = SqliteHistory::open(&path).unwrap();
        let cancel = AtomicBool::new(false);
        let page = h.search(&query("needle", Seq(0), 0, &cancel)).unwrap();
        assert_eq!(page.next, Some(Seq(1)));
        assert!(page.hits.is_empty());
        let tail = h
            .search(&query("needle", page.next.unwrap(), 0, &cancel))
            .unwrap();
        assert_eq!(tail.hits, [Seq(2)]);
        assert!(tail.next.is_none());
    }

    #[test]
    fn empty_previews_still_consume_the_page_budget() {
        let (_t, path) = fixture(&[(1, ""), (2, "needle")]);
        let h = SqliteHistory::open(&path).unwrap();
        let cancel = AtomicBool::new(false);
        let page = h.search(&query("needle", Seq(0), 1, &cancel)).unwrap();
        assert_eq!(page.next, Some(Seq(1)));
        assert!(page.hits.is_empty());
        let tail = h.search(&query("needle", Seq(1), 1, &cancel)).unwrap();
        assert_eq!(tail.hits, [Seq(2)]);
        assert!(tail.next.is_none());
    }

    #[test]
    fn paged_scan_finds_matches_beyond_one_budget_and_resumes() {
        let pad = "x".repeat(4096);
        let second = format!("{pad} NEEDLE_HERE {pad}");
        let (_t, path) = fixture(&[
            (1, "first record only"),
            (2, &second),
            (3, "tail NEEDLE_HERE"),
        ]);
        let h = SqliteHistory::open(&path).unwrap();
        let cancel = AtomicBool::new(false);
        // One small budget per page: no page can see every match at once.
        let mut after = Seq(0);
        let mut hits = Vec::new();
        let mut pages = 0;
        loop {
            let page = h
                .search(&query("needle_here", after, 100, &cancel))
                .unwrap();
            pages += 1;
            hits.extend(page.hits);
            let Some(next) = page.next else { break };
            after = next;
            assert!(pages < 16, "scan did not resume to completion");
        }
        assert_eq!(hits, [Seq(2), Seq(3)]);
        assert!(pages > 1, "fixture should require multiple pages");
    }

    #[test]
    fn cancel_stops_mid_scan_and_resumes_from_the_cursor() {
        let pad = "y".repeat(64 * 1024);
        let records: Vec<(u64, String)> = (1..=64)
            .map(|seq| (seq, format!("{pad} MARKER_{seq}")))
            .collect();
        let owned: Vec<(u64, &str)> = records.iter().map(|(s, v)| (*s, v.as_str())).collect();
        let (_t, path) = fixture(&owned);
        let h = SqliteHistory::open(&path).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        cancel.store(true, Ordering::Relaxed);
        let page = h
            .search(&query("marker", Seq(0), PAGE_BUDGET, &cancel))
            .unwrap();

        assert_eq!(page.next, Some(Seq(0)));
        // A cancelled scan is resumable, not lost: keep paging to completion.
        let cancel = Arc::new(AtomicBool::new(false));
        let mut after = page.next.unwrap();
        let mut hits = Vec::new();
        loop {
            let page = h
                .search(&query("marker", after, PAGE_BUDGET, &cancel))
                .unwrap();
            hits.extend(page.hits);
            let Some(next) = page.next else { break };
            after = next;
        }
        assert_eq!(hits.len(), 64);
    }

    #[test]
    fn cancel_landing_mid_scan_yields_a_partial_page() {
        let pad = "z".repeat(128 * 1024);
        let records: Vec<(u64, String)> = (1..=256)
            .map(|seq| (seq, format!("{pad} HIT_{seq}")))
            .collect();
        let owned: Vec<(u64, &str)> = records.iter().map(|(s, v)| (*s, v.as_str())).collect();
        let (_t, path) = fixture(&owned);
        let h = SqliteHistory::open(&path).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let stop = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            token.store(true, Ordering::Relaxed);
        });
        let page = h
            .search(&query("hit_", Seq(0), 64 * 1024 * 1024, &cancel))
            .unwrap();
        stop.join().unwrap();
        // 32 MB of entry text cannot finish in 2 ms; the scan must stop early.

        assert!(page.hits.len() < 256);
        assert!(page.next.is_some());
    }

    #[test]
    fn search_never_takes_the_writer_lease_or_blocks_close() {
        let temp = Temp(tempfile::tempdir().unwrap());
        let path = temp.0.path().join("session.db");
        let db = SqliteJournal::open_new(&path, SessionId("search".into())).unwrap();
        insert_result(&db, 1, "lease needle");
        insert_result(&db, 2, "plain record");
        let h = SqliteHistory::open(&path).unwrap();
        let cancel = AtomicBool::new(false);
        // Search while the writer holds the lease: no Busy, no fence.
        let page = h
            .search(&query("needle", Seq(0), PAGE_BUDGET, &cancel))
            .unwrap();
        assert!(page.next.is_none() && page.hits == [Seq(1)]);
        assert!(db.head().is_ok());
        // The writer closes while the search handle is open; close does not
        // block on the detached reader.
        drop(db);
        let page = h
            .search(&query("needle", Seq(0), PAGE_BUDGET, &cancel))
            .unwrap();
        assert!(page.next.is_none() && page.hits == [Seq(1)]);
    }

    #[test]
    fn conversation_scan_checks_the_listed_cut_and_skips_non_message_payloads() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session.db");
        let id = SessionId("search".into());
        let db = SqliteJournal::open_new(&path, id.clone()).unwrap();
        insert_result(&db, 1, "tool output");
        let entry = Entry::SteerAdmitted {
            turn: TurnId(1),
            key: None,
            wall_ms: crate::WallMs(1),
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("correction".into())],
            },
        };
        db.db
            .execute(
                "INSERT INTO entries (seq, kind, turn, req_key, input_hash, body)
             VALUES (300, ?1, 1, NULL, NULL, ?2)",
                params![entry.kind(), serde_json::to_vec(&entry).unwrap()],
            )
            .unwrap();
        let scan = |id: &SessionId, at, cancel| {
            SqliteHistory::any_message(
                &path,
                id,
                Seq(at),
                super::super::read::tip(&db.db, Seq(300)).unwrap(),
                || cancel,
                |text| {
                    assert_eq!(text, "correction");
                    true
                },
            )
            .unwrap()
        };
        assert!(scan(&id, 300, false));
        assert!(!scan(&id, 300, true));
        assert!(!scan(&SessionId("different".into()), 300, false));
        assert!(!scan(&id, 301, false));
        assert!(db.head().is_ok());
    }

    #[test]
    fn case_insensitive_ascii_and_message_content_are_searchable() {
        let temp = Temp(tempfile::tempdir().unwrap());
        let path = temp.0.path().join("session.db");
        let db = SqliteJournal::open_new(&path, SessionId("search".into())).unwrap();
        let msg = Message {
            role: Role::User,
            parts: vec![ContentPart::Text("Quiet NEEDLE in user text".into())],
        };
        let entry = Entry::TurnStarted {
            turn: TurnId(1),
            origin: Default::default(),
            key: None,
            input: msg,
            wall_ms: crate::WallMs(1),
        };
        db.db
            .execute(
                "INSERT INTO entries (seq, kind, turn, req_key, input_hash, body)
                 VALUES (1, ?1, ?2, NULL, NULL, ?3)",
                params![entry.kind(), 1_i64, serde_json::to_vec(&entry).unwrap()],
            )
            .unwrap();
        let h = SqliteHistory::open(&path).unwrap();
        let cancel = AtomicBool::new(false);
        let page = h
            .search(&query("quiet needle", Seq(0), PAGE_BUDGET, &cancel))
            .unwrap();
        assert!(page.next.is_none() && page.hits == [Seq(1)]);
    }
}
