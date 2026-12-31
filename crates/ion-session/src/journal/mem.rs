use std::collections::{HashMap, VecDeque};

use sha2::{Digest, Sha256};

use super::{
    CommitOutcome, CommitPlan, Entry, Journal, JournalError, JournalHead, KeyReceipt,
    PreparedCommit, Record, TurnOutcome, prepare_commit, storage,
};
use crate::{ArtifactId, ArtifactRef, RequestKey, Seq, SessionId, TurnId};

const ARTIFACT_BUDGET: usize = 32 * 1024 * 1024;

pub struct MemJournal {
    head: JournalHead,
    records: Vec<Record>,
    keys: HashMap<RequestKey, KeyReceipt>,
    outcomes: HashMap<TurnId, (TurnOutcome, Seq)>,
    artifacts: Artifacts,
    fault: Option<Fault>,
    fenced: bool,
}

enum Fault {
    Clean,
    Uncertain,
}

impl MemJournal {
    pub const ARTIFACT_LIMIT: usize = 2 * 1024 * 1024;

    fn writable(&self) -> Result<(), JournalError> {
        if self.fenced {
            Err(JournalError::Fenced)
        } else {
            Ok(())
        }
    }

    pub fn write_artifact(
        &mut self,
        id: ArtifactId,
        mut raw: Vec<u8>,
        complete: bool,
    ) -> Result<ArtifactRef, JournalError> {
        self.writable()?;
        let complete = complete && raw.len() <= Self::ARTIFACT_LIMIT;
        raw.truncate(Self::ARTIFACT_LIMIT);
        if id.0.len() > 256 || self.artifact(&id).is_some() {
            return Err(storage("oversized or duplicate memory artifact ID"));
        }
        let id = ArtifactId(id.0.into_boxed_str().into_string());
        let span = ArtifactRef {
            id,
            bytes: raw.len() as u64,
            sha256: Sha256::digest(&raw).into(),
            complete,
        };
        self.artifacts.insert(span.clone(), raw.into_boxed_slice());
        Ok(span)
    }

    pub fn artifact(&self, id: &ArtifactId) -> Option<&[u8]> {
        self.artifacts.blobs.get(id).map(|(_, raw)| raw.as_ref())
    }

    pub fn new(session: SessionId) -> Self {
        Self {
            head: JournalHead::empty(session),
            records: Vec::new(),
            keys: HashMap::new(),
            outcomes: HashMap::new(),
            artifacts: Artifacts::default(),
            fault: None,
            fenced: false,
        }
    }

    /// Import only settled conversation history. Admission keys, mutable scratch
    /// and raw captures are local to the parent, not capabilities of the child.
    pub fn from_delegated_prefix(
        session: SessionId,
        records: Vec<Record>,
    ) -> Result<Self, JournalError> {
        let mut journal = Self::new(session.clone());
        journal.head = super::fold_head(session, &records)?;
        if journal.head.active.is_some() {
            return Err(super::transition(
                "delegated prefix contains an unfinished turn",
            ));
        }
        journal.head.scratch = Default::default();
        for rec in &records {
            if let Entry::TurnEnded { turn, outcome, .. } = &rec.entry {
                journal.outcomes.insert(*turn, (outcome.clone(), rec.seq));
            }
        }
        journal.records = records;
        Ok(journal)
    }

    /// Visit the assistant or operator output and settlement of one completed turn.
    pub fn visit_turn_output(
        &self,
        turn: TurnId,
        mut visit: impl FnMut(&Record),
    ) -> Result<(), JournalError> {
        self.writable()?;
        let Some((_, end)) = self.outcomes.get(&turn) else {
            return Ok(());
        };
        let end = self.records.partition_point(|rec| rec.seq <= *end);
        let start = self.records[..end]
            .iter()
            .rposition(|rec| {
                matches!(
                    rec.entry,
                    Entry::TurnStarted { .. } | Entry::OperatorStarted { .. }
                )
            })
            .ok_or_else(|| storage("missing settled turn start"))?;
        let operator = matches!(self.records[start].entry, Entry::OperatorStarted { .. });
        for rec in &self.records[start..end] {
            if matches!(
                rec.entry,
                Entry::OperatorStarted { .. }
                    | Entry::AssistantCommitted { .. }
                    | Entry::AgentSetupFailed { .. }
                    | Entry::AgentInterrupted { .. }
                    | Entry::ModelAborted { .. }
                    | Entry::TurnEnded { .. }
            ) || matches!(&rec.entry, Entry::ToolResult { evidence, .. } if operator || evidence.reply().is_some())
            {
                visit(rec);
            }
        }
        Ok(())
    }

    pub fn fail_next_clean(&mut self) {
        self.fault = Some(Fault::Clean);
    }

    pub fn fail_next_uncertain(&mut self) {
        self.fault = Some(Fault::Uncertain);
    }

    pub fn reopen(&self) -> Self {
        Self {
            head: self.head.clone(),
            records: self.records.clone(),
            keys: self.keys.clone(),
            outcomes: self.outcomes.clone(),
            artifacts: self.artifacts.clone(),
            fault: None,
            fenced: false,
        }
    }
}

impl Journal for MemJournal {
    fn head(&self) -> Result<JournalHead, JournalError> {
        self.writable()?;
        Ok(self.head.clone())
    }

    fn commit(&mut self, plan: CommitPlan) -> Result<CommitOutcome, JournalError> {
        self.writable()?;
        let (head, records) = match prepare_commit(
            &self.head,
            plan,
            |key| self.lookup_key(key),
            |seq| {
                Ok(self
                    .records
                    .binary_search_by_key(&seq, |r| r.seq)
                    .is_ok_and(|i| matches!(self.records[i].entry, super::Entry::TurnEnded { .. })))
            },
        )? {
            PreparedCommit::Apply { head, records } => (head, records),
            PreparedCommit::Existing(old) => return Ok(CommitOutcome::Existing(old)),
        };

        // Validate the entire batch before updating any receipt or outcome.
        for span in records.iter().filter_map(|rec| rec.entry.artifact()) {
            if self.artifacts.blobs.get(&span.id).map(|(sealed, _)| sealed) != Some(span) {
                return Err(storage("tool result references an unsealed artifact"));
            }
        }
        let fault = self.fault.take();
        if matches!(fault, Some(Fault::Clean)) {
            return Err(storage("simulated clean failure"));
        }
        for rec in &records {
            if let Some(receipt) = rec.admission_receipt() {
                self.keys.insert(receipt.key.clone(), receipt);
            }
            if let Entry::TurnEnded { turn, outcome, .. } = &rec.entry {
                self.outcomes.insert(*turn, (outcome.clone(), rec.seq));
            }
        }
        self.records.extend_from_slice(&records);
        self.head = head;
        if matches!(fault, Some(Fault::Uncertain)) {
            self.fenced = true;
            return Err(JournalError::CommitUncertain(
                "simulated lost acknowledgment".into(),
            ));
        }
        Ok(CommitOutcome::Applied(records))
    }

    fn lookup_key(&self, key: &RequestKey) -> Result<Option<KeyReceipt>, JournalError> {
        self.writable()?;
        Ok(self.keys.get(key).cloned().map(|mut rec| {
            rec.ended = self
                .outcomes
                .get(&rec.turn)
                .map(|(outcome, _)| outcome.clone());
            rec
        }))
    }

    fn records_from(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        self.writable()?;
        let i = self.records.partition_point(|rec| rec.seq <= after);
        Ok(self.records[i..].iter().take(limit).cloned().collect())
    }
}

#[derive(Clone, Default)]
struct Artifacts {
    // Keyed lookup for reads/writes; `order` is the FIFO eviction queue.
    blobs: HashMap<ArtifactId, (ArtifactRef, Box<[u8]>)>,
    order: VecDeque<ArtifactId>,
    bytes: usize,
}

impl Artifacts {
    fn insert(&mut self, span: ArtifactRef, raw: Box<[u8]>) {
        // Charge metadata even for empty captures.
        let n = raw.len() + 1024;
        while self.bytes + n > ARTIFACT_BUDGET
            && let Some(old) = self.order.pop_front()
        {
            if let Some((_, evicted)) = self.blobs.remove(&old) {
                self.bytes -= evicted.len() + 1024;
            }
        }
        self.bytes += n;
        self.order.push_back(span.id.clone());
        self.blobs.insert(span.id.clone(), (span, raw));
    }
}
