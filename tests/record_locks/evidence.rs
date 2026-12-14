//! Verify evidence at the wire boundary, including lost or stale acknowledgments.
use std::time::Duration;

use futures::poll;
use mapepire::{Error, RecordLockError, RecordLockStatus as Status};
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::time::{advance, pause, resume, timeout};

use super::peer::{LIMIT, fixture};

#[tokio::test]
async fn test_unsent_before_poll_and_while_saturated() {
    let (pool, [mut peer]) = fixture(Some(1)).await;
    let (first, acquire) = pool.acquire_tracked(1);
    assert_eq!(first.status(), Status::Pending);
    drop(acquire);
    assert_eq!(first.status(), Status::NotSent);
    assert!(first.owner().is_none());

    let (held, opening) = peer.acquire(&pool, 2).await;
    let (queued, acquire) = pool.acquire_tracked(1);
    assert_ne!(first.id(), queued.id());
    let mut acquire = Box::pin(acquire);
    assert!(poll!(&mut acquire).is_pending());
    drop(acquire);
    assert_eq!(queued.status(), Status::NotSent);
    assert!(queued.owner().is_none());
    peer.release(held, &opening).await;
    pool.shutdown().await.unwrap();
    assert_eq!(queued.settled().await, Status::NotSent);
}

#[tokio::test]
async fn test_abandoned_open_waits_for_matching_late_close() {
    for cancelled in [false, true] {
        let (pool, [mut peer]) = fixture(Some(2)).await;
        let (attempt, acquire) = pool.acquire_tracked(1);
        let mut acquire = Box::pin(acquire);
        assert!(poll!(&mut acquire).is_pending());
        let open = peer.open(1).await;
        let owner = attempt.owner().unwrap();
        assert_eq!(owner.pool_id(), attempt.pool_id());
        assert_eq!(owner.index(), 0);
        assert_eq!(open["id"], attempt.id());
        if cancelled {
            drop(acquire);
        } else {
            pause();
            advance(LIMIT + Duration::from_millis(1)).await;
            assert!(matches!(
                acquire.await,
                Err(Error::RecordLock(RecordLockError::Timeout))
            ));
            resume();
        }
        assert_eq!(attempt.status(), Status::Opening);
        let mut outcome = Box::pin(attempt.settled());
        assert!(poll!(&mut outcome).is_pending());
        peer.positioned(&open, 1).await;
        let close = peer.close(&open).await;
        assert_eq!(attempt.owner(), Some(owner));
        assert_eq!(attempt.status(), Status::Closing);
        assert!(poll!(&mut outcome).is_pending());
        peer.send(&close, json!({"success":true})).await;
        assert_eq!(timeout(LIMIT, outcome).await.unwrap(), Status::Closed);
        assert_eq!(attempt.settled().await, Status::Closed);
        pool.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn test_reused_job_name_and_stale_ack_cannot_certify_new_open() {
    let (old_pool, [mut old_peer]) = fixture(Some(1)).await;
    let (old, opening) = old_peer.acquire(&old_pool, 1).await;
    let previous = old.attempt();
    drop(old);
    let old_close = old_peer.close(&opening).await;
    old_peer.send(&old_close, json!({"success":true})).await;
    assert_eq!(
        timeout(LIMIT, previous.settled()).await.unwrap(),
        Status::Closed
    );
    old_pool.shutdown().await.unwrap();

    let (pool, [mut peer]) = fixture(Some(1)).await;
    let (held, opening) = peer.acquire(&pool, 1).await;
    let current = held.attempt();
    let before = previous.owner().unwrap();
    let after = current.owner().unwrap();
    assert_eq!(before.initial_job(), after.initial_job());
    assert_ne!(before.generation(), after.generation());
    assert_ne!(before.pool_id(), after.pool_id());
    assert_ne!(current.id(), previous.id());
    assert_ne!(before, after);
    drop(held);
    let close = peer.close(&opening).await;
    assert_ne!(close["id"], old_close["id"]);
    peer.send(&old_close, json!({"success":true})).await;
    assert_eq!(
        timeout(LIMIT, current.settled()).await.unwrap(),
        Status::Unresolved
    );
    assert!(pool.shutdown().await.is_err());
    assert_eq!(current.settled().await, Status::Unresolved);
    assert_eq!(previous.status(), Status::Closed);
}

#[tokio::test]
async fn test_owner_loss_with_pending_open_and_waiter() {
    let (pool, [mut peer]) = fixture(Some(2)).await;
    let (lock, _) = peer.acquire(&pool, 1).await;
    let held = lock.attempt();
    let (pending, open) = pool.acquire_tracked(2);
    let mut open = Box::pin(open);
    assert!(poll!(&mut open).is_pending());
    peer.open(2).await;
    let (queued, wait) = pool.acquire_tracked(3);
    let mut wait = Box::pin(wait);
    assert!(poll!(&mut wait).is_pending());
    assert_eq!(held.owner(), pending.owner());
    assert_eq!(held.status(), Status::Held);
    assert_eq!(pending.status(), Status::Opening);
    drop(peer);
    assert!(timeout(LIMIT, open).await.unwrap().is_err());
    assert!(timeout(LIMIT, wait).await.unwrap().is_err());
    assert!(pool.shutdown().await.is_err());
    assert_eq!(queued.status(), Status::NotSent);
    assert_eq!(pending.status(), Status::Unresolved);
    assert_eq!(held.status(), Status::Unresolved);

    // Successful replacement on the same reported host job cannot settle
    // either the previous handle or the previous in-flight acquisition.
    let (replacement, [mut peer]) = fixture(Some(1)).await;
    let (new, opening) = peer.acquire(&replacement, 4).await;
    let fresh = new.attempt();
    assert_ne!(fresh.owner(), pending.owner());
    peer.release(new, &opening).await;
    replacement.shutdown().await.unwrap();
    assert_eq!(fresh.status(), Status::Closed);
    assert_eq!(pending.status(), Status::Unresolved);
    assert_eq!(held.status(), Status::Unresolved);
}
