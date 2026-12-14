//! FIFO admission shared by healthy owners. Prune cancelled waiters before
//! checking capacity or duplicate keys, even if every owner is full.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;

use super::{Claim, Failure, Key, Open, RecordLock, RecordLockAttempt, Result};

pub(super) struct Queue {
    pending: Mutex<VecDeque<Open>>,
    keys: Arc<Mutex<HashSet<Key>>>,
    capacity: usize,
    ready: Notify,
}

impl Queue {
    pub fn new(capacity: usize) -> Self {
        Self {
            pending: Mutex::default(),
            keys: Arc::default(),
            capacity,
            ready: Notify::new(),
        }
    }

    pub fn enqueue(
        &self,
        key: Key,
        deadline: Instant,
        attempt: RecordLockAttempt,
    ) -> Result<oneshot::Receiver<Result<RecordLock>>> {
        let mut pending = self.pending.lock().map_err(|_| Failure::Lost)?;
        pending.retain(|open| !open.reply.is_closed());
        let mut keys = self.keys.lock().map_err(|_| Failure::Lost)?;
        if keys.contains(&key) {
            return Err(Failure::Duplicate.into());
        }
        if pending.len() >= self.capacity {
            return Err(Failure::Busy.into());
        }
        keys.insert(key.clone());
        drop(keys);
        let claim = Claim {
            attempt,
            key,
            keys: self.keys.clone(),
        };
        let (reply, rx) = oneshot::channel();
        pending.push_back(Open {
            claim,
            reply,
            deadline,
        });
        drop(pending);
        self.ready.notify_one();
        Ok(rx)
    }

    pub async fn next(&self) -> Result<Open> {
        loop {
            let notified = self.ready.notified();
            tokio::pin!(notified);
            // Register before inspecting the queue so two simultaneous pushes
            // cannot collapse into a single wakeup for two sleeping owners.
            notified.as_mut().enable();
            if let Some(open) = self.pending.lock().map_err(|_| Failure::Lost)?.pop_front() {
                return Ok(open);
            }
            notified.await;
        }
    }
}
