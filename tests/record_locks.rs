//! Offline lock-owner protocol tests. The mock controls individual replies so
//! cancellation and close ordering do not depend on fixed sleeps.

#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
mod common;

#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
mod tests {
    use std::time::Duration;

    use futures::{SinkExt, StreamExt, poll};
    use mapepire::{DaemonServer, Error, RecordLock, RecordLockError, RecordLockPool, TlsConfig};
    use pretty_assertions::assert_eq;
    use serde_json::{Value, json};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;
    use tokio_rustls::server::TlsStream;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::{WebSocketStream, accept_async};

    use super::common;

    const LIMIT: Duration = Duration::from_secs(5);

    struct Peer(WebSocketStream<TlsStream<TcpStream>>);

    impl Peer {
        async fn read(&mut self, kind: &str) -> Value {
            let message = timeout(LIMIT, self.0.next())
                .await
                .expect("wire deadline")
                .expect("socket closed")
                .expect("receive WebSocket frame");
            let request: Value =
                serde_json::from_slice(&message.into_data()).expect("request JSON");
            assert_eq!(request["type"], kind);
            request
        }

        async fn send(&mut self, request: &Value, mut reply: Value) {
            reply["id"] = request["id"].clone();
            self.0
                .send(Message::text(reply.to_string()))
                .await
                .expect("write reply");
        }

        async fn open(&mut self, key: i32) -> Value {
            let request = self.read("prepare_sql_execute").await;
            assert_eq!(request["rows"], 1);
            assert_eq!(request["parameters"], json!([key]));
            let sql = request["sql"].as_str().expect("SQL").replace('"', "");
            assert!(sql.contains("TESTLIB.ITEMS"));
            assert!(sql.contains("K = ?"));
            assert!(sql.contains("FOR UPDATE"));
            request
        }

        async fn positioned(&mut self, request: &Value, key: i32) {
            // Live replies can omit is_done. The opening id wins over cont_id.
            self.send(
                request,
                json!({
                    "success": true, "has_results": true, "cont_id": "unused",
                    "data": [{"K": key, "NAME": "test"}]
                }),
            )
            .await;
        }

        async fn grant(&mut self, key: i32) -> Value {
            let request = self.open(key).await;
            self.positioned(&request, key).await;
            request
        }

        async fn acquire(&mut self, pool: &RecordLockPool, key: i32) -> (RecordLock, Value) {
            let (handle, request) = tokio::join!(pool.acquire(key), self.grant(key));
            let handle = handle.expect("positioned cursor");
            assert_eq!(handle.row().get::<i32>("K").unwrap(), key);
            (handle, request)
        }

        async fn close(&mut self, opening: &Value) -> Value {
            let request = self.read("sqlclose").await;
            assert_eq!(request["cont_id"], opening["id"]);
            assert_ne!(request["id"], opening["id"]);
            request
        }

        async fn acknowledge(&mut self, opening: &Value) {
            let request = self.close(opening).await;
            self.send(&request, json!({"success": true})).await;
        }

        async fn release(&mut self, handle: RecordLock, opening: &Value) {
            let (outcome, ()) = tokio::join!(handle.release(), self.acknowledge(opening));
            outcome.expect("acknowledged close");
        }
    }

    async fn fixture<const JOBS: usize>(capacity: Option<usize>) -> (RecordLockPool, [Peer; JOBS]) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (acceptor, cert) = common::mock_server::mint_localhost_tls();
        let server = DaemonServer::builder()
            .host("127.0.0.1")
            .port(listener.local_addr().unwrap().port())
            .user("TESTUSER")
            .password(common::dummy_password())
            .tls(TlsConfig::Ca(cert))
            .build()
            .unwrap();
        let mut builder = RecordLockPool::builder(server, "TESTLIB", "ITEMS", "K");
        if let Some(cap) = capacity {
            builder = builder
                .max_jobs(JOBS)
                .max_locks_per_job(cap)
                .acquire_timeout(LIMIT)
                .release_timeout(Duration::from_secs(1));
        }

        let accept = async {
            let mut peers = Vec::new();
            for job in 1..=JOBS {
                let (tcp, _) = listener.accept().await.unwrap();
                let tls = acceptor.accept(tcp).await.unwrap();
                let mut peer = Peer(accept_async(tls).await.unwrap());
                let request = peer.read("connect").await;
                assert_eq!(request["technique"], "tcp");
                let props = request["props"].as_str().expect("explicit JDBC options");
                for setting in [
                    "auto commit=false",
                    "transaction isolation=read committed",
                    "block criteria=0",
                    "prefetch=false",
                    "lazy close=false",
                ] {
                    assert!(props.split(';').any(|p| p.trim() == setting), "{setting}");
                }
                peer.send(
                    &request,
                    json!({"success":true, "job":format!("{job:06}/USER/MOCK")}),
                )
                .await;
                peers.push(peer);
            }
            peers.try_into().unwrap_or_else(|_| unreachable!())
        };
        let (pool, peers) = timeout(LIMIT, async {
            tokio::join!(Box::pin(builder.build()), Box::pin(accept))
        })
        .await
        .expect("owner setup deadline");
        (pool.expect("connect lock owners"), peers)
    }

    #[tokio::test]
    async fn test_invalid_configuration_fails_before_connecting() {
        let server = || {
            DaemonServer::builder()
                .host("127.0.0.1")
                .port(0)
                .user("TESTUSER")
                .password(common::dummy_password())
                .build()
                .unwrap()
        };
        let mut custom = server();
        custom.jdbc_props = Some("auto commit=true".into());
        let builder = || RecordLockPool::builder(server(), "TESTLIB", "ITEMS", "K");
        for invalid in [
            builder().max_jobs(0),
            builder().max_locks_per_job(0),
            builder().max_jobs(usize::MAX),
            builder().acquire_timeout(Duration::ZERO),
            builder().release_timeout(Duration::MAX),
            RecordLockPool::builder(custom, "TESTLIB", "ITEMS", "K"),
            RecordLockPool::builder(server(), "TESTLIB", "ITEMS; COMMIT", "K"),
            RecordLockPool::builder(server(), "TESTLIB", "ITEMS", "K OR 1=1"),
        ] {
            assert!(matches!(
                Box::pin(invalid.build()).await,
                Err(Error::RecordLock(RecordLockError::InvalidConfig))
            ));
        }
    }

    #[tokio::test]
    async fn test_default_owner_holds_ten_cursors_and_releases_independently() {
        let (pool, [mut peer]) = fixture(None).await;
        let mut handles = Vec::new();
        for key in 1..=10 {
            handles.push(peer.acquire(&pool, key).await);
        }
        assert!(matches!(
            pool.acquire(1).await,
            Err(Error::RecordLock(RecordLockError::Duplicate))
        ));
        let mut next = Box::pin(pool.acquire(11));
        assert!(poll!(&mut next).is_pending());

        let (middle, opening) = handles.remove(4);
        peer.release(middle, &opening).await;
        let (eleventh, request) = tokio::join!(next, peer.grant(11));
        handles.push((eleventh.unwrap(), request));
        for (handle, opening) in handles.into_iter().rev() {
            assert!(!handle.is_lost());
            peer.release(handle, &opening).await;
        }
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_owner_loss_isolated_to_one_job() {
        let (pool, [mut left, mut right]) = fixture(Some(1)).await;
        let mut first = Box::pin(pool.acquire(1));
        assert!(poll!(&mut first).is_pending());
        let (mut owner, mut sibling, request) = tokio::select! {
            request = left.open(1) => (left, right, request),
            request = right.open(1) => (right, left, request),
        };
        owner.positioned(&request, 1).await;
        let a = first.await.unwrap();
        assert!(matches!(
            pool.acquire(1).await,
            Err(Error::RecordLock(RecordLockError::Duplicate))
        ));
        let (b, opening) = sibling.acquire(&pool, 2).await;
        drop(owner);
        timeout(LIMIT, a.lost())
            .await
            .expect("affected owner invalidated");
        assert!(!b.is_lost());
        sibling.release(b, &opening).await;
        assert!(pool.shutdown().await.is_err());
    }

    #[tokio::test]
    async fn test_waiter_timeout_and_cancellation_free_queue_entry_while_saturated() {
        let (pool, [mut peer]) = fixture(Some(1)).await;
        let (a, opening) = peer.acquire(&pool, 1).await;
        tokio::time::pause();
        let mut waiting = Box::pin(pool.acquire(2));
        assert!(poll!(&mut waiting).is_pending());
        tokio::time::advance(LIMIT + Duration::from_millis(10)).await;
        assert!(matches!(
            waiting.await,
            Err(Error::RecordLock(RecordLockError::Timeout))
        ));
        tokio::time::resume();
        // The original lock still fills the job. A retry must be admitted
        // immediately after either timeout or cancellation of a queued open.
        let mut retry = Box::pin(pool.acquire(2));
        assert!(poll!(&mut retry).is_pending());
        drop(retry);
        let mut replacement = Box::pin(pool.acquire(2));
        assert!(poll!(&mut replacement).is_pending());
        peer.release(a, &opening).await;
        let (b, second) = tokio::join!(replacement, peer.grant(2));
        peer.release(b.unwrap(), &second).await;
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_waiters_enter_fifo_and_release_waits_for_ack() {
        let (pool, [mut peer]) = fixture(Some(2)).await;
        let (held, slot) = peer.acquire(&pool, 0).await;
        let (a, first) = peer.acquire(&pool, 1).await;
        let mut b = Box::pin(pool.acquire(2));
        let mut c = Box::pin(pool.acquire(3));
        assert!(poll!(&mut b).is_pending());
        assert!(poll!(&mut c).is_pending());
        assert!(matches!(
            pool.acquire(4).await,
            Err(Error::RecordLock(RecordLockError::Busy))
        ));
        assert!(matches!(
            pool.acquire(2).await,
            Err(Error::RecordLock(RecordLockError::Duplicate))
        ));

        let mut release = Box::pin(a.release());
        assert!(poll!(&mut release).is_pending());
        let close = peer.close(&first).await;
        assert!(poll!(&mut release).is_pending());
        assert!(matches!(
            pool.acquire(1).await,
            Err(Error::RecordLock(RecordLockError::Duplicate))
        ));
        peer.send(&close, json!({"success": true})).await;
        release.await.unwrap();

        let (b, second) = tokio::join!(b, peer.grant(2));
        peer.release(b.unwrap(), &second).await;
        let (c, third) = tokio::join!(c, peer.grant(3));
        peer.release(c.unwrap(), &third).await;
        let (again, reopened) = peer.acquire(&pool, 1).await;
        assert_ne!(reopened["id"], first["id"]);
        peer.release(again, &reopened).await;
        peer.release(held, &slot).await;
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_shutdown_awaits_close_and_invalidates_live_handle() {
        let (pool, [mut peer]) = fixture(Some(1)).await;
        let (a, opening) = peer.acquire(&pool, 1).await;
        let mut shutdown = Box::pin(pool.shutdown());
        assert!(poll!(&mut shutdown).is_pending());
        let close = peer.close(&opening).await;
        assert!(poll!(&mut shutdown).is_pending());
        peer.send(&close, json!({"success":true})).await;
        shutdown.await.unwrap();
        assert!(a.is_lost());
        assert!(matches!(
            a.release().await,
            Err(Error::RecordLock(RecordLockError::Lost))
        ));
    }

    #[tokio::test]
    async fn test_cancelled_open_drains_late_reply_and_drop_closes_sibling() {
        let (pool, [mut peer]) = fixture(Some(2)).await;
        let (a, first) = peer.acquire(&pool, 1).await;
        let mut b = Box::pin(pool.acquire(2));
        assert!(poll!(&mut b).is_pending());
        let second = peer.open(2).await;
        drop(b);
        assert!(matches!(
            pool.acquire(2).await,
            Err(Error::RecordLock(RecordLockError::Duplicate))
        ));

        peer.positioned(&second, 2).await;
        peer.acknowledge(&second).await;
        assert!(!a.is_lost());
        drop(a);
        peer.acknowledge(&first).await;
        let (b, reopened) = peer.acquire(&pool, 2).await;
        peer.release(b, &reopened).await;
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_cancelled_release_deadline_interrupts_blocked_sibling_open() {
        let (pool, [mut peer]) = fixture(Some(3)).await;
        let (a, _) = peer.acquire(&pool, 1).await;
        let (b, _) = peer.acquire(&pool, 2).await;
        let mut blocked = Box::pin(pool.acquire(3));
        assert!(poll!(&mut blocked).is_pending());
        let _opening = peer.open(3).await;

        tokio::time::pause();
        let mut release = Box::pin(a.release());
        assert!(poll!(&mut release).is_pending());
        drop(release);
        tokio::time::advance(Duration::from_millis(1100)).await;
        timeout(Duration::from_millis(100), b.lost())
            .await
            .expect("release deadline");
        tokio::time::resume();
        assert!(matches!(
            blocked.await,
            Err(Error::RecordLock(RecordLockError::Lost))
        ));
        assert!(pool.shutdown().await.is_err());
    }

    #[tokio::test]
    async fn test_cancelled_release_finishes_before_next_admission() {
        let (pool, [mut peer]) = fixture(Some(1)).await;
        let (a, first) = peer.acquire(&pool, 1).await;
        let mut release = Box::pin(a.release());
        assert!(poll!(&mut release).is_pending());
        let close = peer.close(&first).await;
        drop(release);
        let mut b = Box::pin(pool.acquire(2));
        assert!(poll!(&mut b).is_pending());
        peer.send(&close, json!({"success": true})).await;
        let (b, second) = tokio::join!(b, peer.grant(2));
        peer.release(b.unwrap(), &second).await;
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_invalid_results_close_even_at_eof_and_can_reacquire() {
        use RecordLockError::{NotFound, NotPositioned};

        let (pool, [mut peer]) = fixture(Some(1)).await;
        for (data, done, has_results, expected) in [
            (json!([]), true, true, NotFound),
            (json!([{"K":1}]), true, true, NotPositioned),
            (json!([{"K":1}]), false, false, NotPositioned),
            (json!([{"K":2}]), false, true, NotPositioned),
            (json!([{"K":1},{"K":2}]), false, true, NotPositioned),
        ] {
            let reply =
                json!({"success":true, "has_results":has_results, "is_done":done, "data":data});
            let (result, ()) = tokio::join!(pool.acquire(1), async {
                let opening = peer.open(1).await;
                peer.send(&opening, reply).await;
                peer.acknowledge(&opening).await;
            });
            assert!(matches!(result, Err(Error::RecordLock(actual)) if actual == expected));
        }
        let (a, opening) = peer.acquire(&pool, 1).await;
        peer.release(a, &opening).await;
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_failed_open_closes_by_original_id() {
        let (pool, [mut peer]) = fixture(Some(1)).await;
        let (result, ()) = tokio::join!(pool.acquire(1), async {
            let opening = peer.open(1).await;
            peer.send(
                &opening,
                json!({"success":false,"error":"refused","sql_rc":-913}),
            )
            .await;
            peer.acknowledge(&opening).await;
        });
        let Err(Error::Server(error)) = result else {
            panic!("expected a sanitized server error");
        };
        assert_eq!(error.sqlcode, Some(-913));
        assert!(!format!("{error:?}").contains("refused"));
        let (a, opening) = peer.acquire(&pool, 1).await;
        peer.release(a, &opening).await;
        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_unconfirmed_close_invalidates_siblings() {
        for reply in [
            Some(json!({"success":false,"error":"unknown cursor"})),
            Some(json!({"type":"sql_closed","success":false})),
            Some(json!({"type":"pong","success":false})),
            None,
        ] {
            let (pool, [mut peer]) = fixture(Some(2)).await;
            let (a, opening) = peer.acquire(&pool, 1).await;
            let (b, _) = peer.acquire(&pool, 2).await;
            let (result, ()) = tokio::join!(a.release(), async {
                let close = peer.close(&opening).await;
                if let Some(reply) = reply {
                    peer.send(&close, reply).await;
                }
            });
            assert!(matches!(
                result,
                Err(Error::RecordLock(
                    RecordLockError::Lost | RecordLockError::Timeout
                ))
            ));
            assert!(b.is_lost());
            assert!(matches!(
                b.release().await,
                Err(Error::RecordLock(RecordLockError::Lost))
            ));
            assert!(matches!(
                pool.shutdown().await,
                Err(Error::RecordLock(RecordLockError::Lost))
            ));
        }
    }

    #[tokio::test]
    async fn test_idle_disconnect_invalidates_all_handles_without_reconnect() {
        let (pool, [mut peer]) = fixture(Some(2)).await;
        let (a, _) = peer.acquire(&pool, 1).await;
        let (b, _) = peer.acquire(&pool, 2).await;
        let mut pending = Box::pin(pool.acquire(3));
        assert!(poll!(&mut pending).is_pending());
        drop(peer);
        timeout(LIMIT, b.lost())
            .await
            .expect("idle connection loss should propagate");
        assert!(matches!(
            pending.await,
            Err(Error::RecordLock(RecordLockError::Lost))
        ));
        assert!(matches!(
            a.release().await,
            Err(Error::RecordLock(RecordLockError::Lost))
        ));
        assert!(matches!(
            pool.acquire(3).await,
            Err(Error::RecordLock(RecordLockError::Lost))
        ));
        assert!(pool.shutdown().await.is_err());
    }
}
