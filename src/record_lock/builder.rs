//! Validation and connection setup. Ordinary pools keep their own profile.
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::timeout;

use super::projection::Statement;
use super::{Failure, LockColumn, LockProjection, RecordLockPool};
use crate::{DaemonServer, Job, Result};

const PROFILE: &str = "auto commit=false;transaction isolation=read committed;block criteria=0;prefetch=false;lazy close=false";

#[derive(Clone)]
pub(super) struct Settings {
    pub statement: Arc<Statement>,
    pub capacity: usize,
    pub release: Duration,
}

/// Settings for a [`RecordLockPool`].
///
/// ```no_run
/// # async fn example(server: mapepire::DaemonServer) -> mapepire::Result<()> {
/// let pool = mapepire::RecordLockPool::builder(server, "APP", "ITEMS", "ID")
///     .max_jobs(2)
///     .max_locks_per_job(5)
///     .build()
///     .await?;
/// pool.shutdown().await
/// # }
/// ```
pub struct RecordLockPoolBuilder {
    server: DaemonServer,
    schema: String,
    table: String,
    columns: Vec<LockColumn>,
    projection: Option<LockProjection>,
    capacity: usize,
    release: Duration,
    jobs: usize,
    acquire: Duration,
}

impl RecordLockPoolBuilder {
    pub(super) fn new(
        server: DaemonServer,
        schema: &str,
        table: &str,
        columns: Vec<LockColumn>,
        projection: Option<LockProjection>,
    ) -> Self {
        Self {
            server,
            schema: schema.to_ascii_uppercase(),
            table: table.to_ascii_uppercase(),
            jobs: 1,
            acquire: Duration::from_secs(5),
            columns,
            projection,
            capacity: 10,
            release: Duration::from_secs(5),
        }
    }

    /// Override the projection for either builder. No columns are appended.
    ///
    /// ```
    /// # fn configure(b: mapepire::RecordLockPoolBuilder) {
    /// let b = b.projection(mapepire::LockProjection::columns(["STATUS"]));
    /// # }
    /// ```
    #[must_use]
    pub fn projection(mut self, projection: LockProjection) -> Self {
        self.projection = Some(projection);
        self
    }

    /// Number of dedicated jobs to connect eagerly (default one).
    ///
    /// ```
    /// # fn configure(b: mapepire::RecordLockPoolBuilder) {
    /// let b = b.max_jobs(2);
    /// # }
    /// ```
    #[must_use]
    pub fn max_jobs(mut self, value: usize) -> Self {
        self.jobs = value;
        self
    }

    /// Maximum simultaneous locks per job (default ten). One failure can lose the group.
    ///
    /// ```
    /// # fn configure(b: mapepire::RecordLockPoolBuilder) {
    /// let b = b.max_locks_per_job(2);
    /// # }
    /// ```
    #[must_use]
    pub fn max_locks_per_job(mut self, value: usize) -> Self {
        self.capacity = value;
        self
    }

    /// Admission and acquisition deadline (default five seconds). Also bounds each handshake.
    ///
    /// ```
    /// # fn configure(b: mapepire::RecordLockPoolBuilder) {
    /// let b = b.acquire_timeout(std::time::Duration::from_secs(3));
    /// # }
    /// ```
    #[must_use]
    pub fn acquire_timeout(mut self, value: Duration) -> Self {
        self.acquire = value;
        self
    }

    /// Explicit release deadline including queueing (default five seconds).
    ///
    /// ```
    /// # fn configure(b: mapepire::RecordLockPoolBuilder) {
    /// let b = b.release_timeout(std::time::Duration::from_secs(3));
    /// # }
    /// ```
    #[must_use]
    pub fn release_timeout(mut self, value: Duration) -> Self {
        self.release = value;
        self
    }

    /// Connect dedicated jobs with autocommit, blocking, prefetch and lazy close
    /// disabled and read committed isolation. Configure a shorter host record wait.
    ///
    /// # Errors
    /// Rejects custom JDBC properties, invalid identifiers, zero or overflowing
    /// capacity, timeouts outside (0, 24 hours], and failed connections.
    ///
    /// ```no_run
    /// # async fn example(b: mapepire::RecordLockPoolBuilder) -> mapepire::Result<()> {
    /// let pool = b.build().await?;
    /// pool.shutdown().await
    /// # }
    /// ```
    pub async fn build(mut self) -> Result<RecordLockPool> {
        let total = self
            .jobs
            .checked_mul(self.capacity)
            .ok_or(Failure::InvalidConfig)?;
        if total == 0
            || total > tokio::sync::Semaphore::MAX_PERMITS
            || [self.acquire, self.release]
                .iter()
                .any(|d| d.is_zero() || *d > Duration::from_secs(86400))
            || self.server.jdbc_props.is_some()
        {
            return Err(Failure::InvalidConfig.into());
        }
        self.server.jdbc_props = Some(PROFILE.into());
        let statement = Arc::new(Statement::new(
            &self.schema,
            &self.table,
            self.columns,
            self.projection,
        )?);
        let settings = Settings {
            statement,
            capacity: self.capacity,
            release: self.release,
        };
        let inbox = Arc::new(super::queue::Queue::new(total));
        let (stop, _) = watch::channel(());
        let mut owners = Vec::new();
        for _ in 0..self.jobs {
            let job = timeout(self.acquire, Job::connect(&self.server))
                .await
                .map_err(|_| Failure::Timeout)??;
            owners.push(tokio::spawn(super::owner::run(
                job,
                settings.clone(),
                inbox.clone(),
                stop.subscribe(),
            )));
        }
        Ok(RecordLockPool {
            columns: settings.statement.columns.clone(),
            inbox: Arc::downgrade(&inbox),
            stop,
            owners,
            acquire: self.acquire,
        })
    }
}
