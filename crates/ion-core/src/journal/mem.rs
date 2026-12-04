use super::{
    CommitPlan, Journal, JournalError, JournalHead, KeyReceipt, Record, fold_head, prepare,
    receipt, storage,
};
use crate::{RequestKey, Seq, SessionId};

pub struct MemJournal {
    session: SessionId,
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
            session,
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
            session: self.session.clone(),
            records: self.records.clone(),
            fault: None,
            fenced: false,
        }
    }
}

impl Journal for MemJournal {
    fn head(&self) -> Result<JournalHead, JournalError> {
        Ok(fold_head(self.session.clone(), &self.records))
    }

    fn commit(&mut self, plan: CommitPlan) -> Result<Seq, JournalError> {
        if self.fenced {
            return Err(JournalError::Fenced);
        }

        let rev = self.records.last().map_or(Seq(0), |rec| rec.seq);
        let records = prepare(rev, &plan, |key| {
            Ok(receipt(&self.records, key).map(|rec| rec.input_hash))
        })?;
        let Some(last) = records.last().map(|rec| rec.seq) else {
            return Ok(rev);
        };

        let fault = self.fault.take();
        if matches!(fault, Some(Fault::Clean)) {
            return Err(storage("simulated clean failure"));
        }
        self.records.extend(records);
        if matches!(fault, Some(Fault::Uncertain)) {
            self.fenced = true;
            return Err(JournalError::CommitUncertain(
                "simulated lost acknowledgment".into(),
            ));
        }
        Ok(last)
    }

    fn lookup_key(&self, key: &RequestKey) -> Result<Option<KeyReceipt>, JournalError> {
        Ok(receipt(&self.records, key))
    }

    fn records_from(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        let i = self.records.partition_point(|rec| rec.seq <= after);
        Ok(self.records[i..].iter().take(limit).cloned().collect())
    }
}
