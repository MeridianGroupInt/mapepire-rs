//! Routing tests for the §7.3 least-busy-job scan.
//!
//! Per-item `#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]` gating since the
//! mock harness is rustls-only test infrastructure.

#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
mod common;

#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_job_preferred_over_busy() {
    use common::spawn_mock_pool;

    // Build a 2-slot pool. We make Job A "busy" by holding a `Reserved`
    // on it — `Reserved` sets the underlying Job's `in_flight` to the
    // `u32::MAX` routing-skip sentinel, so the §7.3 routing scan must
    // skip that Job. The follow-up `pool.execute()` is forced to land on
    // Job B's socket (a different connection).
    //
    // (Task 22 / PRO-600): the v0.3 step 1 try-idle path called
    // `timeout_get(recycle: ZERO)`, which would time out paused recycle pings
    // and detach connections. The v0.4 registry-backed fast path (`peek_idle`)
    // avoids deadpool's checkout entirely, so that fragility no longer exists.
    let (pool, mock) = spawn_mock_pool(2).await;

    // Pre-warm 2 sockets via concurrent acquires. After the inner block,
    // both sockets are recycled and the pool has 2 idle slots, with
    // both Jobs registered in the routing registry.
    {
        let r1 = Box::pin(pool.acquire()).await.expect("pre-warm reserve A");
        let r2 = Box::pin(pool.acquire()).await.expect("pre-warm reserve B");
        drop(
            Box::pin(r1.execute("SELECT 0 FROM SYSIBM.SYSDUMMY1"))
                .await
                .expect("warmup A"),
        );
        drop(
            Box::pin(r2.execute("SELECT 0 FROM SYSIBM.SYSDUMMY1"))
                .await
                .expect("warmup B"),
        );
    }

    let warmup_sockets = mock.open_socket_count();
    assert!(
        warmup_sockets >= 2,
        "warmup should have opened 2 sockets, got {warmup_sockets}"
    );

    // Pin Job A by holding a `Reserved` on it. Issue a marker SQL so we
    // can identify Job A's socket id later. While `busy_reserved` is
    // alive, Job A's `in_flight` is u32::MAX and the routing scan must
    // skip it.
    let busy_reserved = Box::pin(pool.acquire()).await.expect("acquire busy");
    drop(
        Box::pin(busy_reserved.execute("SELECT BUSY MARKER FROM SYSIBM.SYSDUMMY1"))
            .await
            .expect("busy marker"),
    );
    let busy_socket = mock
        .last_socket_for_sql("BUSY MARKER")
        .expect("BUSY MARKER should appear in mock history");

    // While Job A is pinned, the next `pool.execute()` must route to the
    // OTHER pooled Job — landing on Job B's socket.
    drop(
        Box::pin(pool.execute("SELECT IDLE PREFERRED FROM SYSIBM.SYSDUMMY1"))
            .await
            .expect("idle execute"),
    );
    let idle_socket = mock
        .last_socket_for_sql("IDLE PREFERRED")
        .expect("IDLE PREFERRED should appear in mock history");

    // The critical assertion: the idle execute did NOT pile onto the
    // busy (Reserved-pinned) Job's socket.
    assert_ne!(
        idle_socket, busy_socket,
        "idle Job preferred: pool.execute() must avoid the Reserved-pinned socket {busy_socket}, got {idle_socket}"
    );

    let socket_count = mock.open_socket_count();
    assert!(
        socket_count >= 2,
        "expected at least 2 sockets serviced (idle preferred over busy), got {socket_count}"
    );

    // Release the Reserved so the pool can drain cleanly at end of test.
    drop(busy_reserved);
}

#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saturation_falls_back_to_fair_queue() {
    use std::time::Duration;

    use common::spawn_mock_pool;

    // max_size=2 — both Jobs need to be saturated (>= SATURATION_THRESHOLD = 32).
    // We launch 65 concurrent execute() calls. With the pause held, all
    // requests stack up in_flight on the available Jobs. The 66th call
    // should fall back to fair queueing (wait on get_or_timeout) rather
    // than pile on a saturated Job.
    let (pool, mock) = spawn_mock_pool(2).await;

    let pause_dur = Duration::from_millis(400);
    let pause = mock.pause_responses(pause_dur);

    let mut handles = Vec::with_capacity(65);
    for _ in 0..65 {
        let p = pool.clone();
        handles.push(tokio::spawn(async move {
            let _ = Box::pin(p.execute("SELECT 1 FROM SYSIBM.SYSDUMMY1")).await;
        }));
    }

    // Brief pause to let the 65 requests bind to the 2 connections and stack
    // in_flight up. The mock's pause holds responses, so each request is
    // mid-flight on the dispatcher's pending HashMap.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The 66th call. With saturation logic correctly engaged, it cannot
    // route through least_busy (every candidate is at or above 32) and
    // falls back to get_or_timeout. With the pause still held, that wait
    // doesn't return until the pause releases at least one connection.
    let start = std::time::Instant::now();
    let r = Box::pin(pool.execute("SELECT 2 FROM SYSIBM.SYSDUMMY1")).await;
    let elapsed = start.elapsed();

    // The 66th call must have waited for the pause to release at least one
    // slot — typically ~pause_dur minus some scheduling slack. We accept any
    // elapsed >= 80% of pause_dur as evidence the saturation fallback fired.
    let min_wait = pause_dur.mul_f32(0.8);
    assert!(
        elapsed >= min_wait,
        "expected saturation fallback to wait >= {min_wait:?}, got {elapsed:?}; result: {r:?}"
    );

    drop(pause);
    for h in handles {
        let _ = h.await;
    }
}

/// Regression test: when a `Reserved` connection has an active request in
/// flight (`in_flight == 1`), neither `peek_idle` nor `least_busy` may route
/// unrelated `Pool::execute` calls onto that connection. Previously,
/// `Reserved` stored `u32::MAX` in `in_flight` and the first in-flight request
/// wrapped `u32::MAX.wrapping_add(1)` to `0`, tricking the router into sending
/// one-shot queries onto an active transactional connection.
#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reserved_with_inflight_query_is_never_routed() {
    use std::sync::Arc;
    use std::time::Duration;

    use common::spawn_pool_mock_and_server;

    let (server_arc, mock) = spawn_pool_mock_and_server();
    let pool = Box::pin(
        mapepire::Pool::builder(server_arc)
            .max_size(1)
            .acquire_timeout(Some(Duration::from_millis(80)))
            .build(),
    )
    .await
    .expect("pool builds");

    let conn = Arc::new(Box::pin(pool.acquire()).await.expect("acquire"));
    let pause = mock.pause_responses(Duration::from_millis(400));

    let conn_task = {
        let conn = Arc::clone(&conn);
        tokio::spawn(async move {
            Box::pin(conn.execute("SELECT TX_IN_FLIGHT FROM SYSIBM.SYSDUMMY1"))
                .await
                .expect("tx query succeeds once unpaused");
        })
    };

    assert!(
        mock.wait_for_sql("TX_IN_FLIGHT", Duration::from_secs(2))
            .await,
        "TX_IN_FLIGHT should reach the mock while paused"
    );
    assert_eq!(
        conn.in_flight(),
        1,
        "Reserved must report accurate in_flight == 1 while 1 request is active"
    );

    // The single pool slot is exclusively held by `conn`; `pool.execute` must
    // skip `conn` in both routing tiers, block on fair-queue checkout, and
    // time out with `PoolExhausted` without ever sending `INTRUDER` on `conn`.
    let err = Box::pin(pool.execute("SELECT INTRUDER FROM SYSIBM.SYSDUMMY1"))
        .await
        .expect_err("must not route onto active Reserved connection");
    assert!(
        matches!(err, mapepire::Error::PoolExhausted { .. }),
        "expected PoolExhausted, got {err:?}"
    );
    assert!(
        mock.last_socket_for_sql("INTRUDER").is_none(),
        "INTRUDER SQL must never reach the Reserved socket"
    );

    drop(pause);
    conn_task.await.expect("join tx task");
}

/// Regression test: if a Tier-2 routed `Pool::execute` upgrades a `Weak<Job>`
/// while `Pool::acquire` is mid-recycle (`Job::ping`), `acquire()` waits in
/// `while self.registry.has_routed_refs(&obj)` and, if `acquire_timeout`
/// expires first, `UnreserveOnCancel::drop` clears `reserved` back to `false`
/// so the connection is not permanently wedged.
#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acquire_waits_for_routed_refs_and_unreserves_on_timeout() {
    use std::time::Duration;

    use common::spawn_pool_mock_and_server;

    let (server_arc, mock) = spawn_pool_mock_and_server();
    let pool = Box::pin(
        mapepire::Pool::builder(server_arc)
            .max_size(1)
            .acquire_timeout(Some(Duration::from_millis(120)))
            .build(),
    )
    .await
    .expect("pool builds");

    // Pre-warm the single slot so it sits in deadpool's idle list and will
    // run `JobManager::recycle` (`Ping`) on the next `acquire()`.
    {
        let warmup = Box::pin(pool.acquire()).await.expect("warmup acquire");
        drop(warmup);
    }

    // Pause every mock response for 75ms.
    // 1. `acquire()` starts `recycle()` (`Ping` #1, completes at ~75ms).
    // 2. While `Ping` is in flight (`in_flight == 1`, not yet reserved), a routed
    //    `pool.execute(...)` upgrades `Weak<Job>` via `least_busy_scan` and queues `Sql` behind
    //    `Ping` (completes at ~150ms).
    // 3. When `Ping` finishes at ~75ms, `acquire()` reserves the Job and sees
    //    `has_routed_refs(&obj) == true` until ~150ms, timing out at 120ms and firing
    //    `UnreserveOnCancel::drop`.
    let pause = mock.pause_responses(Duration::from_millis(75));

    let acquire_pool = pool.clone();
    let acquire_task = tokio::spawn(async move { Box::pin(acquire_pool.acquire()).await });

    // Give `acquire_task` a moment to pop the idle slot and enqueue `Ping`.
    tokio::time::sleep(Duration::from_millis(15)).await;

    let execute_pool = pool.clone();
    let execute_task = tokio::spawn(async move {
        Box::pin(execute_pool.execute("SELECT ROUTED_DURING_RECYCLE FROM SYSIBM.SYSDUMMY1")).await
    });

    let Err(err) = acquire_task.await.expect("join acquire_task") else {
        panic!("expected acquire to time out waiting for routed ref");
    };
    assert!(
        matches!(err, mapepire::Error::PoolExhausted { .. }),
        "expected acquire to time out waiting for routed ref, got {err:?}"
    );

    execute_task
        .await
        .expect("join execute_task")
        .expect("routed execute succeeds");
    drop(pause);

    // Because `UnreserveOnCancel::drop` cleared `reserved`, the connection is
    // still healthy and routable / acquirable afterwards.
    let conn = Box::pin(pool.acquire())
        .await
        .expect("re-acquire after UnreserveOnCancel");
    drop(conn);
}

#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
#[tokio::test]
async fn refused_close_replaces_only_job_on_next_call_without_replay() {
    let (pool, mock) = common::spawn_mock_pool(1).await;
    mock.refuse_next_close();
    let result = Box::pin(pool.execute_with("VALUES (?)", &[serde_json::json!(1)])).await;
    assert!(matches!(result, Err(mapepire::Error::Transport(_))));
    Box::pin(pool.execute("VALUES 2"))
        .await
        .expect("fresh connection");
    assert_eq!(mock.open_socket_count(), 2);
    assert_eq!(mock.observed_sql(), ["VALUES (?)", "VALUES 2"]);
}
