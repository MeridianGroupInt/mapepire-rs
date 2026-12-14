//! Verify job-scoped overrides with real contention on a caller-reserved row.
use std::collections::HashSet;
use std::time::Duration;

use futures::FutureExt;
use futures::future::join_all;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};

use super::builder::Settings;
use super::owner::{close, position};
use super::{Failure, Key, RecordLockAttempt};
use crate::{Error, Job, Request, Response, Result};

const SECOND: Duration = Duration::from_secs(1);
const UNVERIFIED: Failure = Failure::NativeWaitUnverified;

#[derive(Clone)]
pub(super) struct NativeWait {
    pub file: String,
    pub wait: Duration,
}

pub(super) fn validate(
    wait: Duration,
    acquire: Duration,
    release: Duration,
) -> std::result::Result<(), Failure> {
    if (wait != SECOND && wait != 2 * SECOND) || acquire.min(release) < wait + 2 * SECOND {
        return Err(Failure::InvalidConfig);
    }
    Ok(())
}

// Catalog names enter a CL command inside a SQL literal. Do not quote,
// case-fold or otherwise transform unsupported names into different ones.
fn system_name(value: &str) -> Option<String> {
    let name = value.trim_end_matches(' ');
    (!name.is_empty()
        && name.len() <= 10
        && name.bytes().enumerate().all(|(i, c)| {
            c.is_ascii_uppercase()
                || matches!(c, b'#' | b'@' | b'$')
                || (i > 0 && (c.is_ascii_digit() || c == b'_'))
        }))
    .then(|| name.to_owned())
}

pub(super) async fn resolve(
    job: &Job,
    schema: &str,
    table: &str,
    limit: Duration,
) -> Result<String> {
    let id = job.ids().next();
    let request = Request::PrepareSqlExecute {
        id: id.clone(),
        sql: "SELECT SYSTEM_TABLE_NAME FROM QSYS2.SYSTABLES \
              WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND TABLE_TYPE IN ('T', 'P')"
            .into(),
        parameters: Some(vec![vec![schema.into(), table.into()]]),
        rows: Some(2),
        terse: None,
    };
    let Ok(Ok(rows)) = timeout(limit, crate::Rows::execute(job.handle(), request, 2)).await else {
        return Err(UNVERIFIED.into());
    };
    let q = rows.first_page();
    if q.id != id || !q.success || !q.has_results || !q.is_done || q.data.len() != 1 {
        return Err(UNVERIFIED.into());
    }
    q.data[0]
        .get("SYSTEM_TABLE_NAME")
        .and_then(|v| v.as_str())
        .and_then(system_name)
        .ok_or_else(|| UNVERIFIED.into())
}

// Use raw requests so neither SQL tracing nor forwarded diagnostics expose
// setup commands. A successful CALL alone is never proof of effectiveness.
async fn command(job: &Job, command: &str, limit: Duration) -> Result<()> {
    let id = job.ids().next();
    let request = Request::Sql {
        id: id.clone(),
        sql: format!("CALL QSYS2.QCMDEXC('{command}')"),
        parameters: None,
        rows: Some(1),
        terse: None,
    };
    match timeout(limit, job.send(request)).await {
        Ok(Ok(Response::QueryResult(q)))
            if q.id == id && q.success && !q.has_results && q.is_done =>
        {
            Ok(())
        }
        Ok(Ok(Response::QueryResult(q))) if q.id == id && !q.success => Err(UNVERIFIED.into()),
        Ok(Ok(Response::Error(e))) if e.id == id && !e.success => Err(UNVERIFIED.into()),
        _ => Err(Failure::Lost.into()),
    }
}

impl NativeWait {
    // Allow a second for reply and failed-open cleanup after queueing.
    // A sibling release has its own additional second for the queued close.
    pub fn can_dispatch(&self, remaining: Duration) -> bool {
        remaining >= self.wait + SECOND
    }

    pub async fn remove(&self, job: &Job, limit: Duration) -> Result<()> {
        command(job, &format!("DLTOVR FILE({}) LVL(*JOB)", self.file), limit)
            .await
            .map_err(|_| Failure::Lost.into())
    }

    pub async fn verify(
        &self,
        blocker: &Job,
        owners: &[Job],
        settings: &Settings,
        key: &Key,
        cancelled: &oneshot::Sender<()>,
        attempts: &[RecordLockAttempt],
    ) -> Result<()> {
        if cancelled.is_closed() {
            return Err(UNVERIFIED.into());
        }
        let mut names = HashSet::new();
        let all = std::iter::once(blocker).chain(owners);
        if all.clone().any(|job| {
            let name = job.initial_job().trim();
            name.is_empty() || !names.insert(name)
        }) {
            return Err(UNVERIFIED.into());
        }

        let apply = format!(
            "OVRDBF FILE({}) TOFILE(*FILE) WAITRCD({}) OVRSCOPE(*JOB)",
            self.file,
            self.wait.as_secs()
        );
        let changes = join_all(
            all.clone()
                .map(|job| command(job, &apply, settings.release)),
        )
        .await;
        let mut result = if changes.iter().all(Result::is_ok) && !cancelled.is_closed() {
            self.contend(blocker, owners, settings, key, cancelled, attempts)
                .await
        } else if changes.iter().any(is_lost) {
            Err(Failure::Lost.into())
        } else {
            Err(UNVERIFIED.into())
        };

        // On any failure unwind all acknowledged overrides, including those
        // on owners that completed their own checks successfully.
        if changes.first().is_some_and(Result::is_ok)
            && self.remove(blocker, settings.release).await.is_err()
        {
            result = Err(Failure::Lost.into());
        }
        if owners
            .iter()
            .any(|job| job.handle().closed().now_or_never().is_some())
        {
            result = Err(Failure::Lost.into());
        }
        if result.is_err() {
            let cleanup = owners
                .iter()
                .zip(changes.iter().skip(1))
                .filter(|(_, change)| change.is_ok())
                .map(|(job, _)| self.remove(job, settings.release));
            if join_all(cleanup).await.iter().any(Result::is_err) {
                return Err(Failure::Lost.into());
            }
        }
        result
    }

    async fn contend(
        &self,
        blocker: &Job,
        owners: &[Job],
        settings: &Settings,
        key: &Key,
        cancelled: &oneshot::Sender<()>,
        attempts: &[RecordLockAttempt],
    ) -> Result<()> {
        let (blocker_attempt, attempts) = attempts.split_last().ok_or(Failure::Lost)?;
        if attempts.len() != owners.len()
            || !blocker_attempt.dispatch(&blocker_attempt.owner().ok_or(Failure::Lost)?)
        {
            return Err(Failure::Lost.into());
        }
        let opening = position(
            blocker,
            blocker_attempt.id(),
            &settings.statement,
            key,
            true,
        );
        tokio::pin!(opening);
        let first = timeout(self.wait + SECOND, &mut opening).await;
        let late = first.is_err();
        let opened = match first {
            Ok(result) => result,
            Err(_) => timeout(settings.release, opening)
                .await
                .map_err(|_| Failure::Lost)?,
        };
        if is_lost(&opened) {
            blocker_attempt.finish();
        } else if opened.is_ok() {
            blocker_attempt.held();
        }
        if late
            || opened.is_err()
            || cancelled.is_closed()
            || blocker.handle().closed().now_or_never().is_some()
        {
            close(blocker, blocker_attempt, Instant::now() + settings.release).await?;
            return Err(if is_lost(&opened) {
                Failure::Lost
            } else {
                UNVERIFIED
            }
            .into());
        }

        let probes = join_all(
            owners
                .iter()
                .zip(attempts)
                .map(|(job, attempt)| self.probe(job, settings, key, attempt)),
        );
        tokio::pin!(probes);
        let finished = timeout(self.wait + SECOND, &mut probes).await;
        // Never cancel an outstanding open on timeout. Free the blocker,
        // then drain any late grants and explicitly close their opening IDs.
        let released = close(blocker, blocker_attempt, Instant::now() + settings.release).await;
        let on_time = finished.is_ok();
        let results = match finished {
            Ok(results) => results,
            Err(_) => timeout(settings.release, probes)
                .await
                .map_err(|_| Failure::Lost)?,
        };
        released?;
        if results.iter().any(is_lost) {
            return Err(Failure::Lost.into());
        }
        if !on_time || results.iter().any(Result::is_err) {
            return Err(UNVERIFIED.into());
        }
        Ok(())
    }

    async fn probe(
        &self,
        job: &Job,
        settings: &Settings,
        key: &Key,
        attempt: &RecordLockAttempt,
    ) -> Result<()> {
        if !attempt.dispatch(&attempt.owner().ok_or(Failure::Lost)?) {
            return Err(Failure::Lost.into());
        }
        let started = Instant::now();
        let result = position(job, attempt.id(), &settings.statement, key, true).await;
        let elapsed = started.elapsed();
        if is_lost(&result) {
            attempt.finish();
        } else if result.is_ok() {
            attempt.held();
        }
        close(job, attempt, Instant::now() + settings.release).await?;
        if is_lost(&result) {
            return Err(Failure::Lost.into());
        }
        if matches!(result, Err(Error::RecordLock(Failure::Contended)))
            && (self.wait..self.wait + SECOND).contains(&elapsed)
            && started.elapsed() < self.wait + SECOND
        {
            Ok(())
        } else {
            Err(UNVERIFIED.into())
        }
    }
}

fn is_lost<T>(result: &Result<T>) -> bool {
    matches!(result, Err(Error::RecordLock(Failure::Lost)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{NativeWait, SECOND, system_name, validate};

    #[test]
    fn test_validate_whole_seconds_and_deadline_margins() {
        for wait in [
            Duration::ZERO,
            Duration::from_millis(1500),
            3 * SECOND,
            Duration::MAX,
        ] {
            assert!(validate(wait, 5 * SECOND, 5 * SECOND).is_err());
        }
        for wait in [SECOND, 2 * SECOND] {
            let min = wait + 2 * SECOND;
            let short = min.checked_sub(Duration::from_nanos(1)).unwrap();
            assert!(validate(wait, min, min).is_ok());
            assert!(validate(wait, short, min).is_err());
            assert!(validate(wait, min, short).is_err());
            let native = NativeWait {
                file: "TEST".into(),
                wait,
            };
            assert!(native.can_dispatch(min.checked_sub(SECOND).unwrap()));
            assert!(!native.can_dispatch(short.checked_sub(SECOND).unwrap()));
        }
    }

    #[test]
    fn test_system_name_only_accepts_simple_cl_names() {
        assert_eq!(system_name("@FILE_1#  ").as_deref(), Some("@FILE_1#"));
        for name in [
            "",
            "  ",
            "A1234567890",
            "A/B",
            "'X'",
            "F(X)",
            "*ALL",
            "A;B",
            "a",
            "1A",
            "A\n",
        ] {
            assert!(system_name(name).is_none());
        }
    }
}
