//! Deferred reclamation of old snapshots.
//!
//! When the writer publishes a version, the previous one is usually still referenced by readers
//! in the middle of a query. Whoever drops the last reference frees the nodes that version does
//! not share with its successor: thousands of nodes after a large group. Left alone, that cost
//! lands on a reader, as a latency spike in the middle of a query. Instead the writer hands every
//! replaced version to this thread, which holds it for a grace period (far longer than a query)
//! and then drops it, so the freeing almost always happens here.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::collection::CollectionState;

const GRACE: Duration = Duration::from_millis(50);

pub(crate) struct Reclaimer {
    tx: mpsc::Sender<(Instant, Arc<CollectionState>)>,
}

impl Reclaimer {
    pub(crate) fn start() -> std::io::Result<Reclaimer> {
        let (tx, rx) = mpsc::channel::<(Instant, Arc<CollectionState>)>();
        std::thread::Builder::new().name("sdb-reclaim".into()).spawn(move || {
            let mut retired = VecDeque::new();
            loop {
                match rx.recv_timeout(GRACE) {
                    Ok(item) => retired.push_back(item),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                while retired.front().is_some_and(|(t, _): &(Instant, _)| t.elapsed() >= GRACE) {
                    retired.pop_front();
                }
            }
        })?;
        Ok(Reclaimer { tx })
    }

    /// Takes ownership of a replaced version and drops it after the grace period.
    pub(crate) fn retire(&self, old: Arc<CollectionState>) {
        // If the thread is gone (process shutting down) the version is dropped right here.
        let _ = self.tx.send((Instant::now(), old));
    }
}
