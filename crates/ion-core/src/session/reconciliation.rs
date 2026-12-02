//! Bounded reads of acknowledged journal facts, independent of selected context.
use serde::{Deserialize, Serialize};

use super::{
    ContextPosition, Session, SessionEntry, SessionError, UnfinishedWork, journal::JournalIdentity,
    store,
};

/// An exclusive entry anchor in one append-only journal incarnation. Zero
/// denotes the beginning. Identity and sequence are not content hashes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalBookmark {
    pub session: uuid::Uuid,
    /// The stable provider Session ID, which changes on a journal copy.
    pub journal: uuid::Uuid,
    pub entry: u64,
}

/// The acknowledged revision, selected context head and unfinished observation
/// from one instant. Later appends do not change this cut. Continuations rely
/// on append-only storage; the identity and frontier checks do not detect
/// arbitrary rewrites that preserve those coordinates.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct JournalCut {
    position: ContextPosition,
    unfinished: Option<UnfinishedWork>,
    #[serde(skip)]
    identity: JournalIdentity,
}

impl JournalCut {
    pub fn position(&self) -> ContextPosition {
        self.position
    }

    pub fn unfinished(&self) -> Option<UnfinishedWork> {
        self.unfinished
    }

    /// Produce a bookmark for a consumed entry (or zero). Creating a bookmark
    /// does not check the entry; the next read validates its anchor.
    pub fn bookmark(&self, entry: u64) -> JournalBookmark {
        JournalBookmark {
            session: self.identity.session,
            journal: self.identity.provider_session,
            entry,
        }
    }
}

/// Contiguous typed journal facts starting at `after + 1`, including facts
/// outside the selected context. Empty only at the cut's end. Each read owns
/// at most 128 encoded entries and 256 KiB of encoded bodies, except that a
/// larger first entry (within the journal codec limit) is returned by itself.
#[derive(Debug)]
pub struct JournalPage {
    pub cut: JournalCut,
    pub after: u64,
    pub entries: Vec<SessionEntry>,
}

pub(super) enum PageStart {
    New(Option<JournalBookmark>),
    Continue(JournalCut, u64),
}

impl Session {
    pub(super) fn read_journal_page(&self, start: PageStart) -> Result<JournalPage, SessionError> {
        let (cut, after, encoded) = self.read_committed(
            |live, header| {
                let identity = live.working.identity();
                if identity != header.identity() {
                    return Err(SessionError::InvalidHistory);
                }
                let position = self.position(live);
                if !self.is_persisted() {
                    // The saved path already checked the frontier when it
                    // pinned WAL; the pathless connection is Store-locked.
                    store::check_read_frontier(&live.connection, position.revision)?;
                }
                match start {
                    PageStart::New(since) => {
                        let after = match since {
                            Some(bookmark)
                                if bookmark.session != identity.session
                                    || bookmark.journal != identity.provider_session
                                    || bookmark.entry > position.revision =>
                            {
                                return Err(SessionError::InvalidJournalBookmark);
                            }
                            Some(bookmark) => bookmark.entry,
                            None => 0,
                        };
                        let unfinished = live.working.state.unfinished();
                        Ok((
                            JournalCut {
                                position,
                                unfinished,
                                identity,
                            },
                            after,
                        ))
                    }
                    PageStart::Continue(cut, after) => {
                        if cut.identity != identity
                            || cut.position.revision > position.revision
                            || after > cut.position.revision
                        {
                            return Err(SessionError::InvalidJournalContinuation);
                        }
                        Ok((cut, after))
                    }
                }
            },
            |connection, (cut, after)| {
                let encoded = store::read_encoded_page(connection, after, cut.position.revision)?;
                Ok((cut, after, encoded))
            },
        )?;
        // Neither the WAL snapshot nor the pathless Store lock survives this
        // point. Codec work still runs inside the retained storage read.
        Ok(JournalPage {
            cut,
            after,
            entries: encoded.decode()?,
        })
    }
}

#[cfg(test)]
mod tests;
