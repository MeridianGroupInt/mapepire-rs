//! Startup evidence survives failed or cancelled builds, including detached cleanup.
use std::sync::{Arc, Mutex, MutexGuard};

use super::{RecordLockAttempt, RecordLockOwner};
use crate::{IdAllocator, Job};

#[derive(Debug, Default)]
struct Entries {
    owners: Vec<RecordLockOwner>,
    probes: Vec<RecordLockAttempt>,
    finished: bool,
}

/// Bounded connection and native-wait probe records for one pool build.
/// Keep this alongside the build future to inspect failed startup.
///
/// ```no_run
/// # async fn inspect(builder: mapepire::RecordLockPoolBuilder) {
/// let (startup, build) = builder.build_tracked();
/// let result = build.await;
/// for probe in startup.probes() {
///     let status = probe.status();
/// }
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct RecordLockStartup {
    pub(super) pool: Arc<str>,
    entries: Arc<Mutex<Entries>>,
}

impl RecordLockStartup {
    /// Identity shared by this build's connections and attempts.
    ///
    /// ```
    /// # fn inspect(startup: &mapepire::RecordLockStartup) {
    /// let pool = startup.pool_id();
    /// # }
    /// ```
    #[must_use]
    pub fn pool_id(&self) -> &str {
        &self.pool
    }

    /// Connected owners in slot order, including the optional temporary blocker.
    ///
    /// ```
    /// # fn inspect(startup: &mapepire::RecordLockStartup) {
    /// let connections = startup.owners();
    /// # }
    /// ```
    #[must_use]
    pub fn owners(&self) -> Vec<RecordLockOwner> {
        self.entries().owners.clone()
    }

    /// Native-wait positioned opens in owner order. Empty without native verification.
    ///
    /// ```
    /// # fn inspect(startup: &mapepire::RecordLockStartup) {
    /// let attempts = startup.probes();
    /// # }
    /// ```
    #[must_use]
    pub fn probes(&self) -> Vec<RecordLockAttempt> {
        self.entries().probes.clone()
    }

    /// Whether registration and probe processing ended, even on build failure.
    /// Until true, a snapshot can be incomplete. Check each terminal status separately.
    ///
    /// ```
    /// # fn inspect(startup: &mapepire::RecordLockStartup) {
    /// if startup.is_finished() {
    ///     let probes = startup.probes();
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.entries().finished
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub(super) struct Registration(pub RecordLockStartup);

impl Registration {
    pub fn new() -> Self {
        Self(RecordLockStartup {
            pool: IdAllocator::new().next().into(),
            entries: Arc::default(),
        })
    }

    pub fn register(&self, job: &Job, native: bool, blocker: bool) -> RecordLockOwner {
        let mut entries = self.0.entries();
        let pool = self.0.pool.clone();
        let owner = RecordLockOwner::new(pool.clone(), entries.owners.len(), blocker, job);
        entries.owners.push(owner.clone());
        if native {
            entries
                .probes
                .push(RecordLockAttempt::new(pool, Some(owner.clone())));
        }
        owner
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        for probe in self.0.probes() {
            probe.finish();
        }
        self.0.entries().finished = true;
    }
}
