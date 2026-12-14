//! Exercise setup, cleanup and normal opens over independent TLS connections.
use std::time::Duration;

use futures::poll;
use mapepire::{
    DaemonServer, Error, LockValue, RecordLockError as Failure, RecordLockPool,
    RecordLockPoolBuilder, RecordLockStatus as Status,
};
use pretty_assertions::assert_eq;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio::time::{advance, pause, resume, timeout};

use super::common;
use super::peer::{LIMIT, Peer, building};

type Build = JoinHandle<mapepire::Result<RecordLockPool>>;
const WAIT: Duration = Duration::from_secs(1);
const APPLY: &str =
    "CALL QSYS2.QCMDEXC('OVRDBF FILE(ITEMS00001) TOFILE(*FILE) WAITRCD(1) OVRSCOPE(*JOB)')";
const REMOVE: &str = "CALL QSYS2.QCMDEXC('DLTOVR FILE(ITEMS00001) LVL(*JOB)')";

fn configure(server: DaemonServer) -> RecordLockPoolBuilder {
    RecordLockPool::builder(server, "TESTLIB", "ITEMS_LONG_NAME", "K")
        .acquire_timeout(3 * WAIT)
        .native_record_wait(WAIT, [LockValue::integer(0)])
}

async fn catalog(peer: &mut Peer, file: &str) {
    let req = peer.read("prepare_sql_execute").await;
    assert_eq!(req["parameters"], json!(["TESTLIB", "ITEMS_LONG_NAME"]));
    let sql = req["sql"].as_str().unwrap();
    assert!(sql.contains("QSYS2.SYSTABLES"));
    assert!(sql.contains("TABLE_TYPE IN ('T', 'P')"));
    peer.send(
        &req,
        json!({"success":true, "has_results":true, "is_done":true,
        "data":[{"SYSTEM_TABLE_NAME":file}]}),
    )
    .await;
    peer.acknowledge(&req).await;
}

async fn command(peer: &mut Peer, expected: &str) {
    let req = peer.read("sql").await;
    assert_eq!(req["sql"], expected);
    peer.send(&req, json!({"success":true, "has_results":false}))
        .await;
}

async fn conflict(peer: &mut Peer, open: &Value) {
    peer.send(
        open,
        json!({"success":false,"sql_rc":-913,"sql_state":"57033"}),
    )
    .await;
}

async fn elapse(duration: Duration) {
    // Advance only between correlated socket operations.
    pause();
    advance(duration).await;
    resume();
}

async fn probe() -> (Build, Peer, Peer, Value, Value) {
    let (_, build, [mut owner, mut blocker]) = building(configure).await;
    catalog(&mut blocker, "ITEMS00001").await;
    command(&mut owner, APPLY).await;
    command(&mut blocker, APPLY).await;
    let held = blocker.grant(0).await;
    let open = owner.open(0).await;
    assert_eq!(open["sql"], held["sql"]);
    (build, owner, blocker, held, open)
}

async fn finish(build: Build) -> mapepire::Result<RecordLockPool> {
    timeout(LIMIT, build).await.unwrap().unwrap()
}

async fn verified() -> (RecordLockPool, Peer) {
    let (build, mut owner, mut blocker, held, open) = probe().await;
    elapse(WAIT).await;
    conflict(&mut owner, &open).await;
    owner.acknowledge(&open).await;
    blocker.acknowledge(&held).await;
    command(&mut blocker, REMOVE).await;
    (finish(build).await.unwrap(), owner)
}

#[tokio::test]
async fn test_build_validates_before_connecting() {
    let builder = || {
        let server = DaemonServer::builder()
            .host("127.0.0.1")
            .port(0)
            .user("TESTUSER")
            .password(common::dummy_password())
            .build()
            .unwrap();
        configure(server)
    };
    for invalid in [
        builder().native_record_wait(Duration::from_millis(500), [LockValue::integer(0)]),
        builder().acquire_timeout(2 * WAIT),
        builder().release_timeout(2 * WAIT),
    ] {
        assert!(matches!(
            invalid.build().await,
            Err(Error::RecordLock(Failure::InvalidConfig))
        ));
    }
    for invalid in [
        builder().native_record_wait(WAIT, []),
        builder().native_record_wait(WAIT, [LockValue::character("x")]),
    ] {
        assert!(matches!(
            invalid.build().await,
            Err(Error::RecordLock(Failure::InvalidKey))
        ));
    }
}

#[tokio::test]
async fn test_build_rejects_unsafe_catalog_result() {
    let (startup, build, [_owner, mut blocker]) = building(configure).await;
    catalog(&mut blocker, "X) *ALL").await;
    assert!(matches!(
        finish(build).await,
        Err(Error::RecordLock(Failure::NativeWaitUnverified))
    ));
    assert!(startup.is_finished());
    assert_eq!(startup.probes().len(), 2);
    assert!(
        startup
            .probes()
            .iter()
            .all(|a| a.status() == Status::NotSent)
    );
}

#[tokio::test]
async fn test_build_denied_override_unwinds_partial_set() {
    let (startup, build, [mut a, mut b, mut blocker]) =
        building(|s| configure(s).max_jobs(2)).await;
    catalog(&mut blocker, "ITEMS00001").await;
    command(&mut blocker, APPLY).await;
    command(&mut a, APPLY).await;
    let req = b.read("sql").await;
    b.send(
        &req,
        json!({"success":false,"error":"sensitive host text","sql_rc":-551}),
    )
    .await;
    command(&mut blocker, REMOVE).await;
    command(&mut a, REMOVE).await;
    assert!(matches!(
        finish(build).await,
        Err(Error::RecordLock(Failure::NativeWaitUnverified))
    ));
    assert!(startup.is_finished());
    assert_eq!(startup.probes().len(), 3);
    assert!(
        startup
            .probes()
            .iter()
            .all(|a| a.status() == Status::NotSent)
    );
}

#[tokio::test]
async fn test_build_checks_every_owner_and_rebuilds() {
    for _ in 0..2 {
        let (startup, build, [mut a, mut b, mut blocker]) =
            building(|s| configure(s).max_jobs(2)).await;
        catalog(&mut blocker, "ITEMS00001").await;
        for peer in [&mut a, &mut b, &mut blocker] {
            command(peer, APPLY).await;
        }
        let held = blocker.grant(0).await;
        let first = a.open(0).await;
        let second = b.open(0).await;
        assert!(!startup.is_finished());
        let owners = startup.owners();
        let probes = startup.probes();
        assert_eq!(owners.len(), 3);
        assert_eq!(probes.len(), 3);
        for (i, open) in [first.clone(), second.clone(), held.clone()]
            .iter()
            .enumerate()
        {
            assert_eq!(owners[i].index(), i);
            assert_eq!(owners[i].is_blocker(), i == 2);
            assert_eq!(probes[i].owner().as_ref(), Some(&owners[i]));
            assert_eq!(probes[i].id(), open["id"]);
            assert_eq!(probes[i].pool_id(), startup.pool_id());
        }
        assert_eq!(probes[2].status(), Status::Held);
        assert_eq!(probes[0].status(), Status::Opening);
        assert!(!format!("{startup:?}").contains("USER"));
        elapse(WAIT).await;
        conflict(&mut a, &first).await;
        a.acknowledge(&first).await;
        assert!(!build.is_finished());
        conflict(&mut b, &second).await;
        b.acknowledge(&second).await;
        blocker.acknowledge(&held).await;
        command(&mut blocker, REMOVE).await;
        let pool = finish(build).await.unwrap();
        assert!(startup.is_finished());
        assert!(probes.iter().all(|a| a.status() == Status::Closed));
        assert!(matches!(
            pool.acquire(0).await,
            Err(Error::RecordLock(Failure::InvalidKey))
        ));
        let (shutdown, (), ()) = tokio::join!(
            pool.shutdown(),
            command(&mut a, REMOVE),
            command(&mut b, REMOVE)
        );
        shutdown.unwrap();
    }
}

#[tokio::test]
async fn test_build_rejects_immediate_or_late_conflict_and_drains_late_grant() {
    for (late, grant) in [(false, false), (true, false), (true, true)] {
        let (build, mut owner, mut blocker, held, open) = probe().await;
        if late {
            elapse(3 * WAIT).await;
            blocker.acknowledge(&held).await;
        }
        if grant {
            owner.positioned(&open, 0).await;
        } else {
            conflict(&mut owner, &open).await;
        }
        owner.acknowledge(&open).await;
        if !late {
            blocker.acknowledge(&held).await;
        }
        command(&mut blocker, REMOVE).await;
        command(&mut owner, REMOVE).await;
        assert!(matches!(
            finish(build).await,
            Err(Error::RecordLock(Failure::NativeWaitUnverified))
        ));
    }
}

#[tokio::test]
async fn test_build_cancelled_during_blocker_open_closes_without_probing() {
    let (startup, build, [mut owner, mut blocker]) = building(configure).await;
    catalog(&mut blocker, "ITEMS00001").await;
    command(&mut owner, APPLY).await;
    command(&mut blocker, APPLY).await;
    let held = blocker.open(0).await;
    build.abort();
    assert!(build.await.is_err());
    assert!(!startup.is_finished());
    let attempts = startup.probes();
    assert_eq!(attempts[1].status(), Status::Opening);
    blocker.positioned(&held, 0).await;
    blocker.acknowledge(&held).await;
    command(&mut blocker, REMOVE).await;
    command(&mut owner, REMOVE).await;
    assert_eq!(
        timeout(LIMIT, attempts[0].settled()).await.unwrap(),
        Status::NotSent
    );
    assert_eq!(attempts[1].status(), Status::Closed);
}

#[tokio::test]
async fn test_failed_build_preserves_per_probe_loss() {
    let (startup, build, [mut owner, mut blocker]) = building(configure).await;
    catalog(&mut blocker, "ITEMS00001").await;
    command(&mut owner, APPLY).await;
    command(&mut blocker, APPLY).await;
    let held = blocker.grant(0).await;
    let open = owner.open(0).await;
    conflict(&mut owner, &open).await;
    let close = owner.close(&open).await;
    owner.send(&close, json!({"success":false})).await;
    blocker.acknowledge(&held).await;
    command(&mut blocker, REMOVE).await;
    command(&mut owner, REMOVE).await;
    assert!(matches!(
        finish(build).await,
        Err(Error::RecordLock(Failure::Lost))
    ));
    assert!(startup.is_finished());
    let probes = startup.probes();
    assert_eq!(probes[0].status(), Status::Unresolved);
    assert_eq!(probes[1].status(), Status::Closed);
}

#[tokio::test]
async fn test_dispatch_refuses_insufficient_remaining_budget() {
    let (pool, mut owner) = verified().await;
    let (control, held) = owner.acquire(&pool, 1).await;
    let mut pending = Box::pin(pool.acquire(2));
    assert!(poll!(&mut pending).is_pending());
    let open = owner.open(2).await;
    let (refused, queued) = pool.acquire_tracked(3);
    let mut queued = Box::pin(queued);
    assert!(poll!(&mut queued).is_pending());
    elapse(Duration::from_millis(1200)).await;
    conflict(&mut owner, &open).await;
    owner.acknowledge(&open).await;
    assert!(matches!(
        pending.await,
        Err(Error::RecordLock(Failure::Contended))
    ));
    assert!(matches!(
        queued.await,
        Err(Error::RecordLock(Failure::Timeout))
    ));
    assert_eq!(refused.status(), Status::NotSent);
    assert!(refused.owner().is_none());
    owner.release(control, &held).await;
    let (again, open) = owner.acquire(&pool, 3).await;
    owner.release(again, &open).await;
    let (shutdown, ()) = tokio::join!(pool.shutdown(), command(&mut owner, REMOVE));
    shutdown.unwrap();
}

#[tokio::test]
async fn test_contention_without_confirmed_close_loses_siblings() {
    let (pool, mut owner) = verified().await;
    let (control, _) = owner.acquire(&pool, 1).await;
    let (result, ()) = tokio::join!(pool.acquire(2), async {
        let open = owner.open(2).await;
        conflict(&mut owner, &open).await;
        let req = owner.close(&open).await;
        owner.send(&req, json!({"success":false})).await;
    });
    assert!(matches!(result, Err(Error::RecordLock(Failure::Lost))));
    assert!(control.is_lost());
    assert!(matches!(
        pool.shutdown().await,
        Err(Error::RecordLock(Failure::Lost))
    ));
}
