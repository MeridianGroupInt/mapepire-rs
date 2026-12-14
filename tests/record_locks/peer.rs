//! Scripted TLS peer for positioned-cursor tests.
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use mapepire::{DaemonServer, RecordLock, RecordLockPool, RecordLockPoolBuilder, TlsConfig};
use pretty_assertions::assert_eq;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::server::TlsStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, accept_async};

use super::common;

pub(super) const LIMIT: Duration = Duration::from_secs(5);

pub(super) struct Peer(WebSocketStream<TlsStream<TcpStream>>);

impl Peer {
    pub(super) async fn read(&mut self, kind: &str) -> Value {
        let message = timeout(LIMIT, self.0.next())
            .await
            .expect("wire deadline")
            .expect("socket closed")
            .expect("receive WebSocket frame");
        let request: Value = serde_json::from_slice(&message.into_data()).expect("request JSON");
        assert_eq!(request["type"], kind);
        request
    }

    pub(super) async fn send(&mut self, request: &Value, mut reply: Value) {
        reply["id"] = request["id"].clone();
        self.0
            .send(Message::text(reply.to_string()))
            .await
            .expect("write reply");
    }

    pub(super) async fn raw_row(&mut self, request: &Value, row: &str) {
        let id = &request["id"];
        let frame = format!(r#"{{"id":{id},"success":true,"has_results":true,"data":[{row}]}}"#);
        self.0
            .send(Message::text(frame))
            .await
            .expect("write raw row");
    }

    pub(super) async fn open(&mut self, key: i32) -> Value {
        let request = self.read("prepare_sql_execute").await;
        assert_eq!(request["rows"], 1);
        assert_eq!(request["parameters"], json!([key]));
        let sql = request["sql"].as_str().expect("SQL").replace('"', "");
        assert!(sql.contains("TESTLIB.ITEMS"));
        assert!(sql.contains("K = ?"));
        assert!(sql.contains("FOR UPDATE"));
        request
    }

    pub(super) async fn positioned(&mut self, request: &Value, key: i32) {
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

    pub(super) async fn grant(&mut self, key: i32) -> Value {
        let request = self.open(key).await;
        self.positioned(&request, key).await;
        request
    }

    pub(super) async fn acquire(&mut self, pool: &RecordLockPool, key: i32) -> (RecordLock, Value) {
        let (handle, request) = tokio::join!(pool.acquire(key), self.grant(key));
        let handle = handle.expect("positioned cursor");
        assert_eq!(handle.row().get::<i32>("K").unwrap(), key);
        (handle, request)
    }

    pub(super) async fn close(&mut self, opening: &Value) -> Value {
        let request = self.read("sqlclose").await;
        assert_eq!(request["cont_id"], opening["id"]);
        assert_ne!(request["id"], opening["id"]);
        request
    }

    pub(super) async fn acknowledge(&mut self, opening: &Value) {
        let request = self.close(opening).await;
        self.send(&request, json!({"success": true})).await;
    }

    pub(super) async fn release(&mut self, handle: RecordLock, opening: &Value) {
        let (outcome, ()) = tokio::join!(handle.release(), self.acknowledge(opening));
        outcome.expect("acknowledged close");
    }
}

pub(super) async fn fixture<const JOBS: usize>(
    capacity: Option<usize>,
) -> (RecordLockPool, [Peer; JOBS]) {
    configured(|server| {
        let mut builder = RecordLockPool::builder(server, "TESTLIB", "ITEMS", "K");
        if let Some(cap) = capacity {
            builder = builder
                .max_jobs(JOBS)
                .max_locks_per_job(cap)
                .acquire_timeout(LIMIT)
                .release_timeout(Duration::from_secs(1));
        }

        builder
    })
    .await
}

pub(super) async fn configured<const JOBS: usize>(
    configure: impl FnOnce(DaemonServer) -> RecordLockPoolBuilder,
) -> (RecordLockPool, [Peer; JOBS]) {
    let (_, building, peers) = building(configure).await;
    let pool = timeout(LIMIT, building)
        .await
        .expect("owner setup deadline")
        .unwrap();
    (pool.expect("connect lock owners"), peers)
}

pub(super) async fn building<const JOBS: usize>(
    configure: impl FnOnce(DaemonServer) -> RecordLockPoolBuilder,
) -> (
    mapepire::RecordLockStartup,
    tokio::task::JoinHandle<mapepire::Result<RecordLockPool>>,
    [Peer; JOBS],
) {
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
    let builder = configure(server);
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
    let (startup, build) = builder.build_tracked();
    let pool = tokio::spawn(build);
    let peers = timeout(LIMIT, accept).await.expect("handshake deadline");
    (startup, pool, peers)
}
