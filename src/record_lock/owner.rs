//! One task owns one job for its lifetime. Never lend it to a caller.
use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};

use super::builder::Settings;
use super::projection::Statement;
use super::{Claim, Close, Failure, Key, Open, RecordLock, RecordLockAttempt, RecordLockOwner};
use crate::{Error, Job, Request, Response, Result, Row, ServerError};

type Inbox = Arc<super::queue::Queue>;

struct Owner {
    job: Job,
    identity: RecordLockOwner,
    settings: Settings,
    active: HashMap<String, Claim>,
    closes: mpsc::UnboundedSender<Close>,
    lost: watch::Sender<bool>,
}

pub(super) async fn run(
    job: Job,
    identity: RecordLockOwner,
    settings: Settings,
    inbox: Inbox,
    stop: watch::Receiver<()>,
) -> Result<()> {
    // Each non-cloneable handle can enqueue exactly one release, so this
    // independent queue is naturally bounded by the job's lock capacity.
    let (closes, rx) = mpsc::unbounded_channel();
    let (lost, mut abort) = watch::channel(false);
    let handle = job.handle();
    let mut owner = Owner {
        job,
        identity,
        settings,
        active: HashMap::new(),
        closes,
        lost,
    };
    tokio::select! {
        biased;
        _ = abort.changed() => Err(Failure::Lost.into()),
        () = handle.closed() => Err(Failure::Lost.into()),
        result = owner.serve(inbox, stop, rx) => result,
    }
}

impl Owner {
    async fn serve(
        &mut self,
        inbox: Inbox,
        mut stop: watch::Receiver<()>,
        mut rx: mpsc::UnboundedReceiver<Close>,
    ) -> Result<()> {
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                Some(request) = rx.recv() => {
                    let claim = self.active.get(&request.id).ok_or(Failure::Lost)?;
                    close(&self.job, &claim.attempt, request.deadline).await?;
                    self.active.remove(&request.id);
                    if let Some(done) = request.done {
                        let _ = done.send(());
                    }
                }
                next = inbox.next(), if self.active.len() < self.settings.capacity => {
                    self.open(next?).await?;
                }
            }
        }
        rx.close();
        let deadline = Instant::now() + self.settings.release;
        for claim in self.active.values() {
            close(&self.job, &claim.attempt, deadline).await?;
        }
        if let Some(native) = &self.settings.native {
            native.remove(&self.job, self.settings.release).await?;
        }
        Ok(())
    }

    async fn open(&mut self, open: Open) -> Result<()> {
        let Open {
            claim,
            reply,
            deadline,
        } = open;
        if reply.is_closed() {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero()
            || self
                .settings
                .native
                .as_ref()
                .is_some_and(|n| !n.can_dispatch(remaining))
        {
            let _ = reply.send(Err(Failure::Timeout.into()));
            return Ok(());
        }
        if !claim.attempt.dispatch(&self.identity) {
            return Ok(());
        }
        let id = claim.attempt.id().to_owned();
        // The caller's deadline does not cancel the wire operation. Drain late
        // replies within a bounded grace period or discard the entire job.
        let result = timeout_at(
            deadline + self.settings.release,
            position(
                &self.job,
                &id,
                &self.settings.statement,
                &claim.key,
                self.settings.native.is_some(),
            ),
        )
        .await
        .map_err(|_| Failure::Lost)?;
        match result {
            Ok(row) if !reply.is_closed() && Instant::now() < deadline => {
                claim.attempt.held();
                let attempt = claim.attempt.clone();
                self.active.insert(id.clone(), claim);
                let lock = RecordLock {
                    attempt,
                    row,
                    id: Some(id),
                    closes: self.closes.clone(),
                    lost: self.lost.clone(),
                    limit: self.settings.release,
                };
                // If cancellation races delivery the undelivered handle's Drop closes it.
                let _ = reply.send(Ok(lock));
            }
            // A transaction rollback or broken connection can destroy *all*
            // cursors. Closing just this statement cannot restore its siblings.
            Err(Error::RecordLock(Failure::Lost)) => return Err(Failure::Lost.into()),
            other => {
                close(
                    &self.job,
                    &claim.attempt,
                    Instant::now() + self.settings.release,
                )
                .await?;
                drop(claim);
                let _ = reply.send(Err(other.err().unwrap_or_else(|| Failure::Timeout.into())));
            }
        }
        Ok(())
    }
}

pub(super) async fn close(job: &Job, opening: &RecordLockAttempt, deadline: Instant) -> Result<()> {
    opening.closing();
    let id = job.ids().next();
    let request = Request::SqlClose {
        id: id.clone(),
        cont_id: opening.id().to_owned(),
    };
    if Instant::now() >= deadline {
        return Err(Failure::Lost.into());
    }
    match timeout_at(deadline, job.send(request)).await {
        Ok(Ok(Response::SqlClosed {
            id: ack,
            success: true,
        })) if ack == id => {
            opening.closed();
            Ok(())
        }
        _ => Err(Failure::Lost.into()),
    }
}

pub(super) async fn position(
    job: &Job,
    id: &str,
    statement: &Statement,
    key: &Key,
    native: bool,
) -> Result<Row> {
    let request = Request::PrepareSqlExecute {
        id: id.to_owned(),
        sql: statement.sql.clone(),
        parameters: Some(vec![key.parameters()]),
        rows: Some(1),
        terse: None,
    };
    // Decode failures may include raw payload data. Retire this job without
    // forwarding the response to the caller.
    let (response, frame) = job
        .handle()
        .send_with_frame(request)
        .await
        .map_err(|_| Failure::Lost)?;
    positioned(response, id, statement, key, &frame, native)
}

fn open_error(sqlcode: Option<i32>, sqlstate: Option<String>, native: bool) -> Error {
    if native && sqlcode == Some(-913) && sqlstate.as_deref() == Some("57033") {
        return Failure::Contended.into();
    }
    if sqlcode == Some(-911)
        || sqlstate
            .as_deref()
            .is_some_and(|s| s.starts_with("40") || s.starts_with("08"))
    {
        return Failure::Lost.into();
    }
    ServerError {
        message: "positioned open failed".into(),
        sqlcode,
        sqlstate: sqlstate.filter(|s| {
            s.len() == 5
                && s.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        }),
        job_name: None,
        diagnostics: vec![],
    }
    .into()
}

fn positioned(
    response: Response,
    id: &str,
    statement: &Statement,
    key: &Key,
    frame: &[u8],
    native: bool,
) -> Result<Row> {
    match response {
        Response::Error(e) if e.id == id && !e.success => {
            Err(open_error(e.sqlcode, e.sqlstate, native))
        }
        Response::QueryResult(mut q) if q.id == id => {
            if !q.success {
                return Err(open_error(q.sqlcode, q.sqlstate, native));
            }
            if q.has_results && q.data.is_empty() {
                return Err(Failure::NotFound.into());
            }
            if !q.has_results || q.is_done || q.data.len() != 1 {
                return Err(Failure::NotPositioned.into());
            }
            let mut data = q.data.pop().ok_or(Failure::NotPositioned)?;
            if !statement.verify(key, &mut data, frame) {
                return Err(Failure::NotPositioned.into());
            }
            Ok(Row::from_lock_map(data))
        }
        _ => Err(Failure::Lost.into()),
    }
}
