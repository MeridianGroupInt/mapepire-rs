//! Validation and connection setup. Ordinary pools keep their own profile.
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::timeout;

use super::{Failure, RecordLockPool};
use crate::{DaemonServer, Job, Result};

const PROFILE: &str = "auto commit=false;transaction isolation=read committed;block criteria=0;prefetch=false;lazy close=false";

#[derive(Clone)]
pub(super) struct Settings {
    pub column: String,
    pub sql: String,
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
    settings: Settings,
    jobs: usize,
    acquire: Duration,
}

fn identifier(s: &str) -> bool {
    s.len() <= 128
        && s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

impl RecordLockPoolBuilder {
    pub(super) fn new(server: DaemonServer, schema: &str, table: &str, column: &str) -> Self {
        Self {
            server,
            schema: schema.to_ascii_uppercase(),
            table: table.to_ascii_uppercase(),
            jobs: 1,
            acquire: Duration::from_secs(5),
            settings: Settings {
                column: column.to_ascii_uppercase(),
                sql: String::new(),
                capacity: 10,
                release: Duration::from_secs(5),
            },
        }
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
        self.settings.capacity = value;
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
        self.settings.release = value;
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
        let s = &mut self.settings;
        let total = self
            .jobs
            .checked_mul(s.capacity)
            .ok_or(Failure::InvalidConfig)?;
        if total == 0
            || total > tokio::sync::Semaphore::MAX_PERMITS
            || [self.acquire, s.release]
                .iter()
                .any(|d| d.is_zero() || *d > Duration::from_secs(86400))
            || ![&self.schema, &self.table, &s.column]
                .iter()
                .all(|name| identifier(name))
            || self.server.jdbc_props.is_some()
        {
            return Err(Failure::InvalidConfig.into());
        }
        self.server.jdbc_props = Some(PROFILE.into());
        s.sql = format!(
            "SELECT * FROM {}.{} WHERE {} = ? FOR UPDATE",
            self.schema, self.table, s.column
        );
        let inbox = Arc::new(super::queue::Queue::new(total));
        let (stop, _) = watch::channel(());
        let mut owners = Vec::new();
        for _ in 0..self.jobs {
            let job = timeout(self.acquire, Job::connect(&self.server))
                .await
                .map_err(|_| Failure::Timeout)??;
            owners.push(tokio::spawn(super::owner::run(
                job,
                s.clone(),
                inbox.clone(),
                stop.subscribe(),
            )));
        }
        Ok(RecordLockPool {
            inbox: Arc::downgrade(&inbox),
            stop,
            owners,
            acquire: self.acquire,
        })
    }
}
