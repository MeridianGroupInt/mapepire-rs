//! A single observation cell per attempt, independent of the caller and the job.
use std::fmt;
use std::sync::Arc;

use tokio::sync::watch;

use crate::{IdAllocator, Job};

/// Identity of one connection. Compare the entire identity to find siblings.
/// IDs are process-local. Persist a distinct application run ID alongside them.
///
/// ```
/// # fn siblings(a: &mapepire::RecordLockOwner, b: &mapepire::RecordLockOwner) {
/// let same_connection = a == b;
/// # }
/// ```
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RecordLockOwner {
    pool: Arc<str>,
    index: usize,
    generation: Arc<str>,
    blocker: bool,
    job: Arc<str>,
}

impl fmt::Debug for RecordLockOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordLockOwner")
            .field("pool", &self.pool)
            .field("index", &self.index)
            .field("generation", &self.generation)
            .field("blocker", &self.blocker)
            .finish_non_exhaustive()
    }
}

impl RecordLockOwner {
    pub(super) fn new(pool: Arc<str>, index: usize, blocker: bool, job: &Job) -> Self {
        Self {
            pool,
            index,
            blocker,
            generation: job.ids().next().into(),
            job: job.initial_job().into(),
        }
    }

    /// Opaque pool instance ID.
    ///
    /// ```
    /// # fn check(owner: &mapepire::RecordLockOwner) {
    /// let pool = owner.pool_id();
    /// # }
    /// ```
    #[must_use]
    pub fn pool_id(&self) -> &str {
        &self.pool
    }

    /// Zero-based slot in this pool. The temporary blocker follows the regular owners.
    ///
    /// ```
    /// # fn check(owner: &mapepire::RecordLockOwner) {
    /// let slot = owner.index();
    /// # }
    /// ```
    #[must_use]
    pub fn index(&self) -> usize {
        self.index
    }

    /// Opaque connection ID, independent of the host job name.
    ///
    /// ```
    /// # fn check(owner: &mapepire::RecordLockOwner) {
    /// let connection = owner.generation();
    /// # }
    /// ```
    #[must_use]
    pub fn generation(&self) -> &str {
        &self.generation
    }

    /// Was this the temporary native-wait blocker?
    ///
    /// ```
    /// # fn check(owner: &mapepire::RecordLockOwner) {
    /// let temporary = owner.is_blocker();
    /// # }
    /// ```
    #[must_use]
    pub fn is_blocker(&self) -> bool {
        self.blocker
    }

    /// Sensitive handshake job name for an authorized observer. Can be empty or reused.
    /// Keep this out of logs. It cannot prove that a particular connection is gone.
    ///
    /// ```
    /// # fn check(owner: &mapepire::RecordLockOwner) {
    /// let available = !owner.initial_job().trim().is_empty();
    /// # }
    /// ```
    #[must_use]
    pub fn initial_job(&self) -> &str {
        &self.job
    }
}

/// Current evidence for one positioned open. Only the last three states are terminal.
///
/// ```
/// # fn check(attempt: &mapepire::RecordLockAttempt) {
/// use mapepire::RecordLockStatus::{Closed, NotSent};
/// let confirmed = matches!(attempt.status(), NotSent | Closed);
/// # }
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RecordLockStatus {
    /// Unpolled, queued or waiting for startup verification.
    Pending,
    /// Committed to dispatch. A grant is possible even after caller timeout.
    Opening,
    /// Positioned cursor. This does not guarantee continued native protection.
    Held,
    /// Draining a resolved open. Close has not yet been confirmed.
    Closing,
    /// Dispatch was prevented.
    NotSent,
    /// The original owner received a matching successful close after the open resolved.
    Closed,
    /// Evidence was lost or incomplete. Never infer clearance from this result.
    Unresolved,
}

use RecordLockStatus::{Closed, Closing, Held, NotSent, Opening, Pending, Unresolved};

#[derive(Debug)]
struct State {
    status: RecordLockStatus,
    owner: Option<RecordLockOwner>,
}

/// Read-only, cloneable evidence for one acquisition or startup probe.
/// Retaining this value keeps no job, key, row or admission capacity alive.
///
/// ```no_run
/// # async fn check(pool: &mapepire::RecordLockPool) {
/// let (attempt, acquire) = pool.acquire_tracked(42);
/// drop(acquire);
/// assert_eq!(attempt.settled().await, mapepire::RecordLockStatus::NotSent);
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct RecordLockAttempt {
    pool: Arc<str>,
    id: Arc<str>,
    state: watch::Sender<State>,
}

impl RecordLockAttempt {
    pub(super) fn new(pool: Arc<str>, owner: Option<RecordLockOwner>) -> Self {
        Self {
            pool,
            id: IdAllocator::new().next().into(),
            state: watch::channel(State {
                status: Pending,
                owner,
            })
            .0,
        }
    }

    /// Opaque process-local ID used for the opening request if dispatched.
    ///
    /// ```
    /// # fn check(a: &mapepire::RecordLockAttempt) {
    /// let open = a.id();
    /// # }
    /// ```
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Pool identity available before polling.
    ///
    /// ```
    /// # fn check(a: &mapepire::RecordLockAttempt) {
    /// let pool = a.pool_id();
    /// # }
    /// ```
    #[must_use]
    pub fn pool_id(&self) -> &str {
        &self.pool
    }

    /// Connection bound before dispatch. Ordinary queued attempts have no owner yet.
    ///
    /// ```
    /// # fn check(a: &mapepire::RecordLockAttempt) {
    /// let owner = a.owner();
    /// # }
    /// ```
    #[must_use]
    pub fn owner(&self) -> Option<RecordLockOwner> {
        self.state.borrow().owner.clone()
    }

    /// Read the latest state without issuing a request.
    ///
    /// ```
    /// # fn check(a: &mapepire::RecordLockAttempt) {
    /// let current = a.status();
    /// # }
    /// ```
    #[must_use]
    pub fn status(&self) -> RecordLockStatus {
        self.state.borrow().status
    }

    /// Wait for immutable evidence. A live handle or unpolled future can keep this
    /// pending indefinitely. Bound your wait and treat timeouts as incomplete.
    ///
    /// ```no_run
    /// # async fn check(a: &mapepire::RecordLockAttempt) {
    /// let outcome = a.settled().await;
    /// # }
    /// ```
    pub async fn settled(&self) -> RecordLockStatus {
        let mut rx = self.state.subscribe();
        loop {
            let status = rx.borrow_and_update().status;
            if matches!(status, NotSent | Closed | Unresolved) {
                return status;
            }
            if rx.changed().await.is_err() {
                return Unresolved;
            }
        }
    }

    // Cancellation and dispatch race under one lock. Never publish NotSent
    // unless the owner is also prevented from crossing this boundary.
    pub(super) fn dispatch(&self, owner: &RecordLockOwner) -> bool {
        self.state.send_if_modified(|s| {
            if s.status != Pending
                || self.pool != owner.pool
                || s.owner.as_ref().is_some_and(|bound| bound != owner)
            {
                return false;
            }
            s.owner = Some(owner.clone());
            s.status = Opening;
            true
        })
    }

    fn transition(&self, next: RecordLockStatus) {
        self.state.send_if_modified(|s| {
            if matches!(
                (s.status, next),
                (Pending, NotSent)
                    | (Opening, Held)
                    | (Opening | Held, Closing)
                    | (Closing, Closed)
                    | (Opening | Held | Closing, Unresolved)
            ) {
                s.status = next;
                true
            } else {
                false
            }
        });
    }

    pub(super) fn held(&self) {
        self.transition(Held);
    }
    pub(super) fn closing(&self) {
        self.transition(Closing);
    }
    pub(super) fn closed(&self) {
        self.transition(Closed);
    }

    // The sole owner of the wire operation is exiting.
    pub(super) fn finish(&self) {
        self.transition(NotSent);
        self.transition(Unresolved);
    }
}

// Captured by the lazy acquisition future even before the first poll.
pub(super) struct Cancel(pub RecordLockAttempt);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.transition(NotSent);
    }
}
