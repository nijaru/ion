use super::{
    CommitOutcome, CommitPlan, Journal, JournalError, JournalHead, KeyReceipt, Prepared, Record,
    prepare, receipt, storage,
};
use crate::{RequestKey, Seq, SessionId};

pub struct MemJournal {
    head: JournalHead,
    records: Vec<Record>,
    fault: Option<Fault>,
    fenced: bool,
}

enum Fault {
    Clean,
    Uncertain,
}

impl MemJournal {
    pub fn new(session: SessionId) -> Self {
        Self {
            head: JournalHead::empty(session),
            records: Vec::new(),
            fault: None,
            fenced: false,
        }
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
            fault: None,
            fenced: false,
        }
    }
}

impl Journal for MemJournal {
    fn head(&self) -> Result<JournalHead, JournalError> {
        if self.fenced {
            return Err(JournalError::Fenced);
        }
        Ok(self.head.clone())
    }

    fn commit(&mut self, plan: CommitPlan) -> Result<CommitOutcome, JournalError> {
        if self.fenced {
            return Err(JournalError::Fenced);
        }

        let (head, records) = match prepare(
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
            Prepared::Apply { head, records } => (head, records),
            Prepared::Existing(old) => return Ok(CommitOutcome::Existing(old)),
        };

        let fault = self.fault.take();
        if matches!(fault, Some(Fault::Clean)) {
            return Err(storage("simulated clean failure"));
        }
        self.records.extend(records);
        self.head = head;
        if matches!(fault, Some(Fault::Uncertain)) {
            self.fenced = true;
            return Err(JournalError::CommitUncertain(
                "simulated lost acknowledgment".into(),
            ));
        }
        Ok(CommitOutcome::Applied(self.head.rev))
    }

    fn lookup_key(&self, key: &RequestKey) -> Result<Option<KeyReceipt>, JournalError> {
        Ok(receipt(&self.records, key))
    }

    fn records_from(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        let i = self.records.partition_point(|rec| rec.seq <= after);
        Ok(self.records[i..].iter().take(limit).cloned().collect())
    }
}
