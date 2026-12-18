use super::*;
use std::{
    cell::Cell,
    future::pending,
    rc::Rc,
    task::{Context, Poll, Waker},
};

// Only the durable image survives a lost writer. This host is intentionally !Send.
struct Writer {
    journal: MemJournal,
    image: Rc<Cell<Option<MemJournal>>>,
}

impl Writer {
    fn new() -> Self {
        Self {
            journal: MemJournal::new(sid()),
            image: Rc::default(),
        }
    }

    async fn append(&mut self, plan: CommitPlan) -> Result<CommitOutcome, JournalError> {
        let result = self.journal.commit(plan);
        self.image.set(Some(self.journal.reopen()));
        result
    }
}

fn poll<T>(future: impl Future<Output = T>) -> Poll<T> {
    std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn dropping_before_or_after_append_loses_the_writer_not_the_durable_prefix() {
    for after in [false, true] {
        let writer = Writer::new();
        let image = writer.image.clone();
        let step = plan(&writer.journal, submit("start")).unwrap();
        let write = step.commit_with(writer, async |w, plan| {
            if after {
                w.append(plan).await?;
            }
            pending::<Result<CommitOutcome, JournalError>>().await
        });
        assert!(poll(write).is_pending());
        assert_eq!(Rc::strong_count(&image), 1);
        assert_eq!(image.take().is_some(), after);
    }
}

#[test]
fn uncertain_append_reopens_as_duplicate_without_dispatch() {
    let mut writer = Writer::new();
    let image = writer.image.clone();
    let step = plan(&writer.journal, submit("start")).unwrap();
    writer.journal.fail_next_uncertain();
    assert!(matches!(
        poll(step.commit_with(writer, Writer::append)),
        Poll::Ready(Err(JournalError::CommitUncertain(_)))
    ));
    assert_eq!(Rc::strong_count(&image), 1);
    let writer = Writer {
        journal: image.take().unwrap(),
        image,
    };
    let retry = plan(&writer.journal, submit("start")).unwrap();
    assert!(matches!(
        poll(
            retry.commit_with(writer, async |_, _| -> Result<_, JournalError> {
                panic!("known duplicate must not append")
            })
        ),
        Poll::Ready(Ok((_, Committed::Existing(_))))
    ));
}

#[test]
fn only_fresh_append_releases_work_with_the_advanced_writer() {
    let writer = Writer::new();
    let first = plan(&writer.journal, submit("start")).unwrap();
    let retry = plan(&writer.journal, submit("start")).unwrap();
    let Poll::Ready(Ok((writer, Committed::Applied(applied)))) =
        poll(first.commit_with(writer, Writer::append))
    else {
        panic!("expected fresh commit")
    };
    model(&applied);
    let Poll::Ready(Ok((writer, Committed::Existing(receipt)))) =
        poll(retry.commit_with(writer, Writer::append))
    else {
        panic!("expected duplicate at append")
    };
    assert_eq!(Some(receipt.turn), applied.receipt);
    assert_eq!(writer.journal.all_records().unwrap(), applied.records);
}
