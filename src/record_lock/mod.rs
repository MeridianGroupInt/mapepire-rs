//! Dedicated positioned cursors for independent record release.
mod builder;
mod decimal;
mod evidence;
mod key;
mod native_wait;
mod owner;
mod projection;
mod queue;
mod startup;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use builder::RecordLockPoolBuilder;
pub use evidence::{RecordLockAttempt, RecordLockOwner, RecordLockStatus};
use key::Key;
pub use key::{LockColumn, LockValue};
pub use projection::LockProjection;
pub use startup::RecordLockStartup;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

use crate::{DaemonServer, RecordLockError as Failure, Result, Row};

/// Dedicated jobs for one base table with a caller-verified unique key.
///
/// Verify native locking with competing writers on your host first. A cursor
/// response alone cannot prove lock ownership. Keep the pool alive while using
/// the handles. Dropping it initiates shutdown. No automatic reconnection.
///
/// ```no_run
/// # async fn example(server: mapepire::DaemonServer) -> mapepire::Result<()> {
/// let pool = mapepire::RecordLockPool::builder(server, "APP", "ITEMS", "ID")
///     .build()
///     .await?;
/// let a = pool.acquire(1).await?;
/// let b = pool.acquire(2).await?;
/// let id: i32 = a.row().get("ID")?;
/// a.release().await?;
/// b.release().await?;
/// pool.shutdown().await
/// # }
/// ```
pub struct RecordLockPool {
    pool: Arc<str>,
    columns: Arc<[LockColumn]>,
    reserved: Option<Key>,
    inbox: std::sync::Weak<queue::Queue>,
    stop: watch::Sender<()>,
    owners: Vec<JoinHandle<Result<()>>>,
    acquire: Duration,
}

// Ownership spans admission through acknowledged close, even after cancellation.
struct Claim {
    attempt: RecordLockAttempt,
    key: Key,
    keys: Arc<Mutex<HashSet<Key>>>,
}
impl Drop for Claim {
    fn drop(&mut self) {
        self.attempt.finish();
        if let Ok(mut keys) = self.keys.lock() {
            keys.remove(&self.key);
        }
    }
}
struct Open {
    claim: Claim,
    reply: oneshot::Sender<Result<RecordLock>>,
    deadline: Instant,
}

impl RecordLockPool {
    /// Select one table and its unique INTEGER key. Use ordinary ASCII
    /// identifiers as for [`Self::builder_with_key`]. Defaults to the full row.
    ///
    /// ```
    /// # fn configure(server: mapepire::DaemonServer) {
    /// let builder = mapepire::RecordLockPool::builder(server, "APP", "ITEMS", "ID");
    /// # }
    /// ```
    #[must_use]
    pub fn builder(
        server: DaemonServer,
        schema: &str,
        table: &str,
        key_column: &str,
    ) -> RecordLockPoolBuilder {
        RecordLockPoolBuilder::new(
            server,
            schema,
            table,
            vec![LockColumn::integer(key_column)],
            None,
        )
    }

    /// Define the ordered columns of a unique base-table key. By default only
    /// key columns are returned. Match the declared types and widths exactly.
    /// Names are folded to uppercase and quoted individually. Use 1–128 ASCII
    /// letters, digits, _, #, @ or $, starting with a letter, #, @ or $.
    ///
    /// ```
    /// # fn configure(server: mapepire::DaemonServer) {
    /// use mapepire::{LockColumn, RecordLockPool};
    /// let builder = RecordLockPool::builder_with_key(
    ///     server,
    ///     "APP",
    ///     "DOCS",
    ///     [
    ///         LockColumn::fixed_char("ORG", 3),
    ///         LockColumn::decimal("DOC#", 19, 2),
    ///     ],
    /// );
    /// # }
    /// ```
    #[must_use]
    pub fn builder_with_key(
        server: DaemonServer,
        schema: &str,
        table: &str,
        columns: impl IntoIterator<Item = LockColumn>,
    ) -> RecordLockPoolBuilder {
        RecordLockPoolBuilder::new(
            server,
            schema,
            table,
            columns.into_iter().collect(),
            Some(LockProjection::KeysOnly),
        )
    }

    /// Queue an exact-key open. The FIFO waiting queue holds one extra batch.
    /// Dropping this future leaves cleanup of sent requests with the owner.
    ///
    /// # Errors
    /// Returns [`crate::RecordLockError`] for duplicates, queue saturation,
    /// timeout, missing records, unusable cursors and loss, or a server error.
    /// With native record wait enabled, a confirmed host conflict and
    /// acknowledged cleanup return [`crate::RecordLockError::Contended`].
    ///
    /// ```no_run
    /// # async fn example(pool: &mapepire::RecordLockPool) -> mapepire::Result<()> {
    /// let lock = pool.acquire(42).await?;
    /// lock.release().await
    /// # }
    /// ```
    pub async fn acquire(&self, key: i32) -> Result<RecordLock> {
        self.acquire_key(&[LockValue::integer(key)]).await
    }

    /// Acquire a unique key with one value per column in definition order.
    /// Equivalent values share a claim across all jobs until confirmed close.
    ///
    /// # Errors
    /// Invalid values and the reserved native-wait verification key return
    /// [`crate::RecordLockError::InvalidKey`] before queueing. Other errors are the same as for
    /// [`Self::acquire`].
    ///
    /// ```no_run
    /// # async fn example(pool: &mapepire::RecordLockPool) -> mapepire::Result<()> {
    /// use mapepire::LockValue;
    /// let lock = pool
    ///     .acquire_key(&[LockValue::character("007"), LockValue::decimal("1.20")])
    ///     .await?;
    /// lock.release().await
    /// # }
    /// ```
    pub async fn acquire_key(&self, values: &[LockValue]) -> Result<RecordLock> {
        self.acquire_key_tracked(values).1.await
    }

    /// Prepare a lazy integer acquisition with an independent evidence handle.
    /// The future has the same errors and deadline as [`Self::acquire`].
    ///
    /// ```no_run
    /// # async fn example(pool: &mapepire::RecordLockPool) -> mapepire::Result<()> {
    /// let (attempt, acquire) = pool.acquire_tracked(42);
    /// let lock = acquire.await?;
    /// lock.release().await?;
    /// assert_eq!(attempt.settled().await, mapepire::RecordLockStatus::Closed);
    /// # Ok(()) }
    /// ```
    pub fn acquire_tracked(
        &self,
        key: i32,
    ) -> (
        RecordLockAttempt,
        impl Future<Output = Result<RecordLock>> + '_,
    ) {
        let (attempt, cancel) = self.prepare();
        (attempt, async move {
            self.acquire_inner(&[LockValue::integer(key)], cancel).await
        })
    }

    /// Prepare a lazy ordered-key acquisition. Keep the first value across timeouts
    /// and cancellation. Only polling the second value starts admission.
    /// Errors are identical to [`Self::acquire_key`].
    ///
    /// ```no_run
    /// # async fn example(pool: &mapepire::RecordLockPool) {
    /// let key = [mapepire::LockValue::character("007")];
    /// let (attempt, acquire) = pool.acquire_key_tracked(&key);
    /// drop(acquire);
    /// assert_eq!(attempt.status(), mapepire::RecordLockStatus::NotSent);
    /// # }
    /// ```
    pub fn acquire_key_tracked<'a>(
        &'a self,
        values: &'a [LockValue],
    ) -> (
        RecordLockAttempt,
        impl Future<Output = Result<RecordLock>> + 'a,
    ) {
        let (attempt, cancel) = self.prepare();
        (attempt, self.acquire_inner(values, cancel))
    }

    fn prepare(&self) -> (RecordLockAttempt, evidence::Cancel) {
        let attempt = RecordLockAttempt::new(self.pool.clone(), None);
        (attempt.clone(), evidence::Cancel(attempt))
    }

    async fn acquire_inner(
        &self,
        values: &[LockValue],
        cancel: evidence::Cancel,
    ) -> Result<RecordLock> {
        let deadline = Instant::now() + self.acquire;
        let key = Key::new(&self.columns, values)?;
        if Some(&key) == self.reserved.as_ref() {
            return Err(Failure::InvalidKey.into());
        }
        // Only live owners retain the queue. Last-owner loss wakes every waiter.
        let rx =
            self.inbox
                .upgrade()
                .ok_or(Failure::Lost)?
                .enqueue(key, deadline, cancel.0.clone())?;
        let lock = timeout_at(deadline, rx)
            .await
            .map_err(|_| Failure::Timeout)?
            .map_err(|_| Failure::Lost)??;
        if lock.is_lost() {
            return Err(Failure::Lost.into());
        }
        Ok(lock)
    }

    /// Stop admission, close outstanding cursors and invalidate all handles.
    ///
    /// # Errors
    /// Reports [`crate::RecordLockError::Lost`] if any owner or close failed.
    ///
    /// ```no_run
    /// # async fn example(pool: mapepire::RecordLockPool) -> mapepire::Result<()> {
    /// pool.shutdown().await
    /// # }
    /// ```
    pub async fn shutdown(self) -> Result<()> {
        self.stop.send_replace(());
        let mut lost = false;
        for task in self.owners {
            lost |= !matches!(task.await, Ok(Ok(())));
        }
        if lost {
            return Err(Failure::Lost.into());
        }
        Ok(())
    }
}

struct Close {
    id: String,
    done: Option<oneshot::Sender<()>>,
    deadline: Instant,
}

/// Non-cloneable positioned row, bound to a single owner generation.
/// Drop queues best-effort cleanup. Prefer [`Self::release`] for confirmation.
///
/// ```no_run
/// # async fn example(lock: mapepire::RecordLock) -> mapepire::Result<()> {
/// let id: i32 = lock.row().get("ID")?;
/// lock.release().await
/// # }
/// ```
#[must_use = "dropping the handle schedules release"]
pub struct RecordLock {
    attempt: RecordLockAttempt,
    row: Row,
    id: Option<String>,
    closes: mpsc::UnboundedSender<Close>,
    lost: watch::Sender<bool>,
    limit: Duration,
}

impl RecordLock {
    /// Retain the opening evidence through release, drop or owner loss.
    ///
    /// ```no_run
    /// # async fn inspect(lock: mapepire::RecordLock) {
    /// let attempt = lock.attempt();
    /// drop(lock);
    /// let result = attempt.settled().await;
    /// # }
    /// ```
    #[must_use]
    pub fn attempt(&self) -> RecordLockAttempt {
        self.attempt.clone()
    }

    /// Opening snapshot. Reading it never advances the cursor.
    ///
    /// ```
    /// # fn read(lock: &mapepire::RecordLock) -> mapepire::Result<()> {
    /// let id: i32 = lock.row().get("ID")?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn row(&self) -> &Row {
        &self.row
    }

    /// Whether loss has been detected. A false result is no liveness guarantee.
    ///
    /// ```
    /// # fn check(lock: &mapepire::RecordLock) {
    /// let lost = lock.is_lost();
    /// # }
    /// ```
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.closes.is_closed() || *self.lost.borrow()
    }

    /// Wait for owner loss or shutdown.
    ///
    /// ```no_run
    /// # async fn watch(lock: &mapepire::RecordLock) {
    /// lock.lost().await;
    /// # }
    /// ```
    pub async fn lost(&self) {
        self.closes.closed().await;
    }

    /// Consume this handle and await an explicit close acknowledgment.
    /// Cancellation after polling leaves the deadline and cleanup active.
    ///
    /// # Errors
    /// [`crate::RecordLockError::Lost`] indicates an uncertain release or lost job.
    ///
    /// ```no_run
    /// # async fn example(lock: mapepire::RecordLock) -> mapepire::Result<()> {
    /// lock.release().await
    /// # }
    /// ```
    pub async fn release(mut self) -> Result<()> {
        let id = self.id.take().ok_or(Failure::Lost)?;
        self.attempt.closing();
        let deadline = Instant::now() + self.limit;
        let (done, rx) = oneshot::channel();
        self.closes
            .send(Close {
                id,
                done: Some(done),
                deadline,
            })
            .map_err(|_| Failure::Lost)?;
        let lost = self.lost.clone();
        // Keep the watchdog running if the caller cancels during a blocked sibling open.
        tokio::spawn(async move {
            if matches!(timeout_at(deadline, rx).await, Ok(Ok(()))) {
                return Ok(());
            }
            lost.send_replace(true);
            Err(Failure::Lost.into())
        })
        .await
        .map_err(|_| Failure::Lost)?
    }
}

impl Drop for RecordLock {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.attempt.closing();
            let _ = self.closes.send(Close {
                id,
                done: None,
                deadline: Instant::now() + self.limit,
            });
        }
    }
}
