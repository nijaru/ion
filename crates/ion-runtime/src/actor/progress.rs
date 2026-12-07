use std::{future::Future, pin::pin, time::Duration};

use ion_core::{LiveTail, TurnId};
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};

use super::store::Port;

#[derive(Clone, Debug)]
pub(crate) struct Progress {
    tx: watch::Sender<LiveTail>,
    slot: usize,
}

impl Progress {
    pub(super) fn new(tx: &watch::Sender<LiveTail>, slot: usize) -> Option<Self> {
        (slot < 8).then(|| Self {
            tx: tx.clone(),
            slot,
        })
    }

    pub(crate) fn report(&self, text: &str) {
        let at = text.ceil_char_boundary(text.len().saturating_sub(2048));
        let text: String = text[at..]
            .chars()
            .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect();
        self.tx.send_if_modified(|live| {
            let tool = &mut live.active_tools[self.slot];
            if tool.output == text {
                return false;
            }
            tool.output = text;
            true
        });
    }
}

pub(super) async fn run<T>(
    jobs: impl Future<Output = T>,
    mut rx: watch::Receiver<LiveTail>,
    port: Port,
    turn: TurnId,
) -> T {
    let mut jobs = pin!(jobs);
    let mut next = Instant::now();
    loop {
        tokio::select! {
            biased;
            out = &mut jobs => return out,
            change = rx.changed() => {
                if change.is_err() {
                    return jobs.await;
                }
            }
        }
        tokio::select! {
            biased;
            out = &mut jobs => return out,
            () = sleep_until(next) => {}
        }
        let tail = rx.borrow_and_update().clone();
        if port.live(turn, tail).await.is_err() {
            return jobs.await;
        }
        next = Instant::now() + Duration::from_millis(100);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ion_core::ActiveTool;

    #[test]
    fn progress_is_bounded_sanitized_and_coalesced_per_slot() {
        let (tx, mut rx) = watch::channel(LiveTail {
            active_tools: ["first", "second"].map(ActiveTool::new).into(),
            ..LiveTail::default()
        });
        let first = Progress::new(&tx, 0).unwrap();
        let second = Progress::new(&tx, 1).unwrap();
        first.report("superseded");
        second.report("independent");
        first.report(&format!("prefix{}\x1b\u{9b}done", "界".repeat(1000)));
        let live = rx.borrow_and_update().clone();
        let output = &live.active_tools[0].output;
        assert!(output.len() <= 2048 && output.starts_with('界') && output.ends_with("done"));
        assert!(!output.chars().any(char::is_control));
        assert_eq!(live.active_tools[1].output, "independent");
        second.report("independent");
        assert!(!rx.has_changed().unwrap());
    }
}
