//! Validation and connection setup. Ordinary pools keep their own profile.
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::timeout;

use super::native_wait::{self, NativeWait};
use super::projection::Statement;
use super::startup::Registration;
use super::{
    Failure, Key, LockColumn, LockProjection, LockValue, RecordLockOwner, RecordLockPool,
    RecordLockStartup,
};
use crate::{DaemonServer, Job, Result};

const PROFILE: &str = "auto commit=false;transaction isolation=read committed;block criteria=0;prefetch=false;lazy close=false";

#[derive(Clone)]
pub(super) struct Settings {
    pub statement: Arc<Statement>,
    pub capacity: usize,
    pub release: Duration,
    pub native: Option<NativeWait>,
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
    native: Option<(Duration, Vec<LockValue>)>,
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
            native: None,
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

    /// Opt in to a job-scoped IBM i record wait of one or two whole seconds.
    /// Both client deadlines must allow at least two additional seconds.
    /// Omit this option to leave the host wait unchanged.
    ///
    /// Reserve an existing unique row on the target base table exclusively
    /// for verification. Supply its key in column order. The pool rejects
    /// normal acquisitions of this key. Each build temporarily connects one
    /// extra job to hold this row while every owner attempts the same open.
    /// Requires catalog access, authority for job-scoped OVRDBF and DLTOVR
    /// via QSYS2.QCMDEXC, and access to the positioned query. See the README
    /// for timing limits and deployment checks.
    ///
    /// ```no_run
    /// # async fn example(server: mapepire::DaemonServer) -> mapepire::Result<()> {
    /// use std::time::Duration;
    ///
    /// use mapepire::{LockValue, RecordLockPool};
    /// // ID 0 exists and is reserved exclusively for startup checks.
    /// let pool = RecordLockPool::builder(server, "APP", "ITEMS", "ID")
    ///     .native_record_wait(Duration::from_secs(1), [LockValue::integer(0)])
    ///     .build()
    ///     .await?;
    /// pool.shutdown().await
    /// # }
    /// ```
    #[must_use]
    pub fn native_record_wait(
        mut self,
        wait: Duration,
        verification_key: impl IntoIterator<Item = LockValue>,
    ) -> Self {
        self.native = Some((wait, verification_key.into_iter().collect()));
        self
    }

    /// Connect dedicated jobs with autocommit, blocking, prefetch and lazy close
    /// disabled and read committed isolation.
    ///
    /// # Errors
    /// Rejects custom JDBC properties, invalid identifiers, zero or overflowing
    /// capacity, timeouts outside (0, 24 hours], and failed connections.
    /// Rejects invalid verification keys or unsafe native waits before connecting.
    /// A failed or inconclusive startup probe prevents admission.
    ///
    /// ```no_run
    /// # async fn example(b: mapepire::RecordLockPoolBuilder) -> mapepire::Result<()> {
    /// let pool = b.build().await?;
    /// pool.shutdown().await
    /// # }
    /// ```
    pub async fn build(self) -> Result<RecordLockPool> {
        self.build_tracked().1.await
    }

    /// Prepare a lazy build and keep evidence even when startup fails or is cancelled.
    /// The returned future reports the same errors as [`Self::build`].
    ///
    /// ```no_run
    /// # async fn inspect(b: mapepire::RecordLockPoolBuilder) -> mapepire::Result<()> {
    /// let (startup, build) = b.build_tracked();
    /// let pool = build.await?;
    /// assert!(startup.is_finished());
    /// pool.shutdown().await
    /// # }
    /// ```
    pub fn build_tracked(
        self,
    ) -> (
        RecordLockStartup,
        impl Future<Output = Result<RecordLockPool>>,
    ) {
        let registration = Registration::new();
        // Keep TLS connection setup off the stack of every caller.
        (
            registration.0.clone(),
            Box::pin(self.build_inner(registration)),
        )
    }

    async fn build_inner(mut self, registration: Registration) -> Result<RecordLockPool> {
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
        let native = self
            .native
            .map(|(wait, values)| {
                native_wait::validate(wait, self.acquire, self.release)?;
                let key = Key::new(&statement.columns, &values)?;
                Ok::<_, Failure>((wait, key))
            })
            .transpose()?;
        let mut settings = Settings {
            statement,
            capacity: self.capacity,
            release: self.release,
            native: None,
        };
        let inbox = Arc::new(super::queue::Queue::new(total));
        let (stop, _) = watch::channel(());
        let mut pool = RecordLockPool {
            pool: registration.0.pool.clone(),
            columns: settings.statement.columns.clone(),
            reserved: None,
            inbox: Arc::downgrade(&inbox),
            stop,
            owners: Vec::new(),
            acquire: self.acquire,
        };
        let mut jobs = Vec::new();
        for _ in 0..self.jobs {
            let job = timeout(self.acquire, Job::connect(&self.server))
                .await
                .map_err(|_| Failure::Timeout)??;
            let identity = registration.register(&job, native.is_some(), false);
            if native.is_some() {
                jobs.push(job);
            } else {
                pool.start(job, identity, &settings, &inbox);
            }
        }
        let Some((wait, key)) = native else {
            return Ok(pool);
        };
        let blocker = timeout(self.acquire, Job::connect(&self.server))
            .await
            .map_err(|_| Failure::Timeout)??;

        registration.register(&blocker, true, true);
        let file = native_wait::resolve(&blocker, &self.schema, &self.table, self.acquire).await?;
        // Once setup can change jobs, retain ownership through cleanup even
        // if build() is cancelled. An undelivered pool initiates shutdown.
        let (cancelled, _guard) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            // Retain the registration guard until detached verification finishes.
            let registration = registration;
            let configured = NativeWait { file, wait };
            configured
                .verify(
                    &blocker,
                    &jobs,
                    &settings,
                    &key,
                    &cancelled,
                    &registration.0.probes(),
                )
                .await?;
            pool.reserved = Some(key);
            settings.native = Some(configured);
            for (job, identity) in jobs.into_iter().zip(registration.0.owners()) {
                pool.start(job, identity, &settings, &inbox);
            }
            Ok(pool)
        })
        .await
        .map_err(|_| Failure::Lost)?
    }
}

impl RecordLockPool {
    fn start(
        &mut self,
        job: Job,
        identity: RecordLockOwner,
        settings: &Settings,
        inbox: &Arc<super::queue::Queue>,
    ) {
        self.owners.push(tokio::spawn(super::owner::run(
            job,
            identity,
            settings.clone(),
            inbox.clone(),
            self.stop.subscribe(),
        )));
    }
}
