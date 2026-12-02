#[cfg(unix)]
use std::path::PathBuf;
use std::{collections::BTreeSet, sync::Arc};

use ion_ai::{Content, Message, ModelRef, Role, Usage};
use rusqlite::{Connection, params};

use super::*;
use crate::TurnEndReason;

#[cfg(unix)]
struct SavedFixture(PathBuf);

#[cfg(unix)]
impl SavedFixture {
    fn new() -> (Self, Arc<Session>) {
        let root = std::env::temp_dir().join(format!("ion-journal-page-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let fixture = Self(root);
        let session = Session::create(fixture.path(), None).unwrap();
        (fixture, Arc::new(session))
    }

    fn path(&self) -> PathBuf {
        self.0.join("session.sqlite")
    }
}

#[cfg(unix)]
impl Drop for SavedFixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn model(name: &str) -> ModelRef {
    ModelRef {
        provider: "fixture".into(),
        model: name.into(),
    }
}

fn model_entry(name: &str) -> SessionEntry {
    SessionEntry::ModelSelected { model: model(name) }
}

async fn walk_across_context_change(session: &Arc<Session>) -> JournalBookmark {
    let reader = session.reader().unwrap();
    let empty = reader.read_entries(None).await.unwrap();
    assert_eq!(empty.cut.position().revision, 0);
    assert_eq!(empty.cut.position().head_entry, 0);
    assert_eq!(empty.cut.unfinished(), None);
    assert_eq!(empty.after, 0);
    assert!(empty.entries.is_empty());

    let (first, _) = session
        .begin_turn("original prompt".into(), model("one"))
        .unwrap();
    session
        .record_assistant(
            first,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("original answer".into())],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let original_end = session.context_position().unwrap().revision;
    session
        .record_compaction(
            original_end,
            "a summary".into(),
            session.view().unwrap().last_execution.unwrap(),
            Usage::unknown(),
        )
        .unwrap();
    let (second, _) = session
        .begin_turn("next prompt".into(), model("one"))
        .unwrap();

    let before = reader
        .read_entries(Some(empty.cut.bookmark(0)))
        .await
        .unwrap();
    assert_eq!(before.cut.position(), session.context_position().unwrap());
    assert_eq!(
        before.cut.unfinished(),
        Some(UnfinishedWork::Turn {
            turn: second,
            pending_tools: None
        })
    );
    assert_eq!(before.after, 0);
    assert_eq!(before.entries.len() as u64, before.cut.position().revision);
    assert!(matches!(
        before.entries[0],
        SessionEntry::TurnStarted { turn: 1, .. }
    ));
    assert!(matches!(
        before.entries[1],
        SessionEntry::Assistant { turn: 1, .. }
    ));
    assert!(matches!(before.entries[3], SessionEntry::Compacted { .. }));
    let before_tail = before.cut.position().revision;
    let bookmark = before.cut.bookmark(before_tail);
    assert_eq!(bookmark.session, session.id());
    assert_eq!(bookmark.journal, session.provider_session_id());

    session
        .end_turn(second, TurnEndReason::Cancelled, &BTreeSet::new())
        .unwrap();
    let selected = session
        .prepare_navigation(session.context_position().unwrap(), 0)
        .unwrap()
        .commit()
        .unwrap();
    assert_ne!(selected.head_entry, before.cut.position().head_entry);

    // Appends did not advance the existing cut, even if the caller had
    // only consumed the first entry of the original page.
    let rest = reader
        .continue_entries(before.cut.clone(), 1)
        .await
        .unwrap();
    assert_eq!(rest.cut, before.cut);
    assert_eq!(rest.after, 1);
    assert_eq!(rest.entries, before.entries[1..]);
    let end = reader
        .continue_entries(before.cut.clone(), before_tail)
        .await
        .unwrap();
    assert_eq!(end.cut, before.cut);
    assert!(end.entries.is_empty());
    let old_empty = reader.continue_entries(empty.cut.clone(), 0).await.unwrap();
    assert_eq!(old_empty.cut, empty.cut);
    assert!(old_empty.entries.is_empty());
    assert!(matches!(
        reader
            .continue_entries(before.cut.clone(), before_tail + 1)
            .await,
        Err(SessionError::InvalidJournalContinuation)
    ));

    let after = reader.read_entries(Some(bookmark)).await.unwrap();
    assert_eq!(after.after, before_tail);
    assert_eq!(after.cut.position(), selected);
    assert_eq!(after.cut.unfinished(), None);
    assert!(matches!(
        after.entries.as_slice(),
        [
            SessionEntry::TurnEnded {
                turn: 2,
                reason: TurnEndReason::Cancelled
            },
            SessionEntry::ContextSelected { head_entry: 0 },
        ]
    ));
    // Both alternatives and the pre-compaction facts are still in append order.
    let all = reader.read_entries(None).await.unwrap();
    assert_eq!(all.entries, [before.entries, after.entries].concat());
    bookmark
}

#[tokio::test]
async fn pathless_cut_survives_appends_and_context_selection() {
    let session = Arc::new(Session::in_memory(None).unwrap());
    walk_across_context_change(&session).await;
}

#[cfg(unix)]
#[tokio::test]
async fn saved_cut_survives_appends_and_bookmark_reopens() {
    let (fixture, session) = SavedFixture::new();
    let bookmark = walk_across_context_change(&session).await;
    let mut encoded = serde_json::to_value(bookmark).unwrap();
    let restored = serde_json::from_value::<JournalBookmark>(encoded.clone()).unwrap();
    assert_eq!(bookmark, restored);
    encoded["other"] = true.into();
    assert!(serde_json::from_value::<JournalBookmark>(encoded).is_err());
    drop(session);

    let reopened = Arc::new(Session::open(fixture.path()).unwrap());
    let after = reopened
        .reader()
        .unwrap()
        .read_entries(Some(restored))
        .await
        .unwrap();
    assert_eq!(after.cut.position(), reopened.context_position().unwrap());
    assert_eq!(after.after, restored.entry);
    assert_eq!(after.entries.len(), 2);
}

#[tokio::test]
async fn bookmarks_and_cuts_validate_identity_and_acknowledged_revision() {
    let session = Arc::new(Session::in_memory(None).unwrap());
    let other = Arc::new(Session::in_memory(None).unwrap());
    let reader = session.reader().unwrap();
    let other_reader = other.reader().unwrap();
    session
        .lock_store()
        .unwrap()
        .append(&[model_entry("one")])
        .unwrap();
    other
        .lock_store()
        .unwrap()
        .append(&[model_entry("one")])
        .unwrap();
    let page = reader.read_entries(None).await.unwrap();
    let bookmark = page.cut.bookmark(1);
    for bad_bookmark in [
        JournalBookmark {
            session: other.id(),
            ..bookmark
        },
        JournalBookmark {
            journal: other.provider_session_id(),
            ..bookmark
        },
        page.cut.bookmark(2),
        page.cut.bookmark(u64::MAX),
    ] {
        assert!(matches!(
            reader.read_entries(Some(bad_bookmark)).await,
            Err(SessionError::InvalidJournalBookmark)
        ));
    }
    assert!(matches!(
        other_reader.continue_entries(page.cut.clone(), 0).await,
        Err(SessionError::InvalidJournalContinuation),
    ));
    {
        let store = session.lock_store().unwrap();
        store
            .connection
            .execute(
                "INSERT INTO entries(seq, body) VALUES (2, ?1)",
                [crate::session::encode_entry(&model_entry("unacknowledged")).unwrap()],
            )
            .unwrap();
    }
    assert!(matches!(
        reader.read_entries(None).await,
        Err(SessionError::InvalidHistory)
    ));
    assert!(matches!(
        reader.continue_entries(page.cut, 1).await,
        Err(SessionError::InvalidHistory)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn saved_reader_checks_contiguity_and_boundaries_but_does_not_replay_prefixes() {
    let (fixture, session) = SavedFixture::new();
    let entries = [model_entry("one"), model_entry("two"), model_entry("three")];
    session.lock_store().unwrap().append(&entries).unwrap();
    let reader = session.reader().unwrap();
    let original = reader.read_entries(None).await.unwrap();
    session
        .lock_store()
        .unwrap()
        .append(&[model_entry("four")])
        .unwrap();

    let db = Connection::open(fixture.path()).unwrap();
    db.execute("DELETE FROM entries WHERE seq = 2", []).unwrap();
    // A gap in the interior is invalid even though MIN/MAX still match.
    assert!(matches!(
        reader.read_entries(None).await,
        Err(SessionError::InvalidHistory)
    ));
    assert!(matches!(
        reader.read_entries(Some(original.cut.bookmark(2))).await,
        Err(SessionError::InvalidHistory),
    ));
    assert!(matches!(
        reader.continue_entries(original.cut.clone(), 2).await,
        Err(SessionError::InvalidHistory)
    ));
    db.execute(
        "INSERT INTO entries(seq, body) VALUES (2, CAST('{}' AS BLOB))",
        [],
    )
    .unwrap();
    assert!(matches!(
        reader.read_entries(None).await,
        Err(SessionError::Json(_))
    ));
    // A valid later anchor need not validate or load its prefix's payloads.
    let suffix = reader
        .read_entries(Some(original.cut.bookmark(3)))
        .await
        .unwrap();
    assert_eq!(suffix.entries, [model_entry("four")]);

    db.execute("UPDATE entries SET body = '{}' WHERE seq = 2", [])
        .unwrap();
    assert!(matches!(
        reader.read_entries(None).await,
        Err(SessionError::InvalidHistory)
    ));
    db.execute("DELETE FROM entries WHERE seq = 3", []).unwrap();
    // The original upper bound is missing after an acknowledged append.
    assert!(matches!(
        reader.continue_entries(original.cut, 0).await,
        Err(SessionError::InvalidHistory)
    ));
}

#[tokio::test]
async fn pathless_pages_bound_rows_and_bytes_and_allow_one_large_entry() {
    let session = Arc::new(Session::in_memory(None).unwrap());
    let mut entries = vec![model_entry("small"); 130];
    entries.extend([
        model_entry(&"a".repeat(200 * 1024)),
        model_entry(&"b".repeat(160 * 1024)),
        model_entry(&"c".repeat(260 * 1024)),
        model_entry("after large"),
    ]);
    session.lock_store().unwrap().append(&entries).unwrap();
    let reader = session.reader().unwrap();
    let first = reader.read_entries(None).await.unwrap();
    assert_eq!(first.entries, entries[..128]);
    for (after, end) in [(128, 131), (131, 132), (132, 133), (133, 134), (134, 134)] {
        let page = reader
            .continue_entries(first.cut.clone(), after as u64)
            .await
            .unwrap();
        assert_eq!(page.after, after as u64);
        assert_eq!(page.cut, first.cut);
        assert_eq!(page.entries, entries[after..end]);
    }
}

#[test]
fn corrupt_body_over_the_codec_limit_is_never_admitted() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE entries (seq INTEGER PRIMARY KEY, body BLOB NOT NULL)")
        .unwrap();
    let small = model_entry("small");
    db.execute(
        "INSERT INTO entries VALUES (1, ?1), (2, zeroblob(?2))",
        params![
            crate::session::encode_entry(&small).unwrap(),
            i64::try_from(crate::session::MAX_ENTRY_BYTES + 1).unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(
        store::read_encoded_page(&db, 0, 2)
            .unwrap()
            .decode()
            .unwrap(),
        [small]
    );
    assert!(matches!(
        store::read_encoded_page(&db, 1, 2),
        Err(SessionError::EntryTooLarge)
    ));
}
