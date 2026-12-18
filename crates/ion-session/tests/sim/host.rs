//! A host with only atomic blob replacement. No native storage or runtime,
//! and no cached head or receipt index survives between calls.
use super::*;
use ion_session::journal::{PreparedCommit, prepare_commit};

struct Blob(Vec<u8>);

impl Blob {
    fn empty() -> Self {
        Self(b"[]".to_vec())
    }

    fn records(&self) -> Vec<Record> {
        serde_json::from_slice(&self.0).unwrap()
    }
}

impl Journal for Blob {
    fn head(&self) -> Result<JournalHead, JournalError> {
        fold_head(sid(), &self.records())
    }

    fn lookup_key(&self, key: &RequestKey) -> Result<Option<KeyReceipt>, JournalError> {
        let records = self.records();
        let Some(mut receipt) = records
            .iter()
            .find_map(|r| r.admission_receipt().filter(|receipt| receipt.key == *key))
        else {
            return Ok(None);
        };
        receipt.ended = records.iter().find_map(|r| match &r.entry {
            Entry::TurnEnded { turn, outcome, .. } if *turn == receipt.turn => {
                Some(outcome.clone())
            }
            _ => None,
        });
        Ok(Some(receipt))
    }

    fn records_from(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        Ok(self
            .records()
            .into_iter()
            .filter(|r| r.seq > after)
            .take(limit)
            .collect())
    }

    fn commit(&mut self, plan: CommitPlan) -> Result<CommitOutcome, JournalError> {
        let mut log = self.records();
        let head = fold_head(sid(), &log)?;
        match prepare_commit(
            &head,
            plan,
            |key| self.lookup_key(key),
            |seq| {
                Ok(log
                    .iter()
                    .any(|r| r.seq == seq && matches!(r.entry, Entry::TurnEnded { .. })))
            },
        )? {
            PreparedCommit::Existing(old) => Ok(CommitOutcome::Existing(old)),
            PreparedCommit::Apply { head, records } => {
                log.extend_from_slice(&records);
                self.0 = serde_json::to_vec(&log).unwrap();
                assert_eq!(self.head()?, head);
                Ok(CommitOutcome::Applied(records))
            }
        }
    }
}

#[test]
fn redelivered_start_after_lost_ack_returns_the_original_receipt() {
    let mut store = Blob::empty();
    let start = plan(&store, submit("start")).unwrap().into_plan().unwrap();
    // The host saved the batch but died before the caller got its reply.
    store.commit(start.clone()).unwrap();
    let mut reopened = Blob(store.0);
    let before = reopened.0.clone();
    let receipt = reopened
        .lookup_key(&RequestKey("request".into()))
        .unwrap()
        .unwrap();
    assert_eq!(reopened.commit(start), Ok(CommitOutcome::Existing(receipt)));
    assert_eq!(reopened.0, before);
    assert!(matches!(
        plan(&reopened, submit("start")).unwrap(),
        Step::Existing(_)
    ));
}

#[test]
fn custom_storage_recovers_from_records_alone() {
    crash_before_model(Blob::empty(), |b| Blob(b.0));
    unsafe_intent(Blob::empty(), |b| Blob(b.0));
    idempotent_intent(Blob::empty(), |b| Blob(b.0));
    stop_mid_tool(Blob::empty(), |b| Blob(b.0));
    key_receipt(Blob::empty());
    steering(Blob::empty());
}
