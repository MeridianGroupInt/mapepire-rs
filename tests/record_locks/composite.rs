//! End-to-end composite key and projection tests over a scripted TLS connection.
use std::collections::BTreeMap;

use futures::poll;
use mapepire::{
    DaemonServer, Error, FromRow, LockColumn as C, LockProjection, LockValue as V,
    RecordLockError as Failure, RecordLockPool as Pool, RecordLockPoolBuilder,
    RecordLockStatus as Status,
};
use pretty_assertions::assert_eq;
use serde_json::json;

use super::peer::configured;

fn builder(server: DaemonServer) -> RecordLockPoolBuilder {
    Pool::builder_with_key(
        server,
        "app$",
        "@docs",
        [
            C::fixed_char("company", 3),
            C::decimal("doc#", 19, 2),
            C::integer("seq"),
            C::fixed_char("@type", 1),
        ],
    )
}

fn key() -> [V; 4] {
    [
        V::character("07"),
        V::decimal("12345678901234567.01"),
        V::integer(-2),
        V::character("A"),
    ]
}

const ROW: &str = r#"{"COMPANY":"07 ","DOC#":12345678901234567.01,"SEQ":-2,"@TYPE":"A"}"#;

#[tokio::test]
async fn test_keys_only_exact_order_validation_and_redaction() {
    #[cfg(feature = "tracing")]
    let (logs, _guard) = capture_logs();
    let (pool, [mut peer]) = configured(builder).await;
    for bad in [
        V::integer(7),
        V::character("0007"),
        V::character("7\t"),
        V::character("£"),
    ] {
        let mut values = key();
        values[0] = bad;
        assert!(matches!(
            pool.acquire_key(&values).await,
            Err(Error::RecordLock(Failure::InvalidKey))
        ));
    }
    for bad in ["1e2", "1.001", "100000000000000000.00", "NaN", "canary"] {
        let mut values = key();
        values[1] = V::decimal(bad);
        assert!(matches!(
            pool.acquire_key(&values).await,
            Err(Error::RecordLock(Failure::InvalidKey))
        ));
    }
    assert!(matches!(
        pool.acquire(1).await,
        Err(Error::RecordLock(Failure::InvalidKey))
    ));
    let values = key();
    let (attempt, acquire) = pool.acquire_key_tracked(&values);
    let (held, opening) = tokio::join!(acquire, async {
        let req = peer.read("prepare_sql_execute").await;
        assert_eq!(
            req["sql"],
            r#"SELECT "COMPANY", "DOC#", "SEQ", "@TYPE" FROM "APP$"."@DOCS" WHERE "COMPANY" = ? AND "DOC#" = ? AND "SEQ" = ? AND "@TYPE" = ? FOR UPDATE"#
        );
        assert_eq!(req["rows"], 1);
        assert_eq!(
            req["parameters"],
            json!(["07", "12345678901234567.01", -2, "A"])
        );
        peer.raw_row(&req, ROW).await;
        req
    });
    let held = held.unwrap();
    assert_eq!(held.attempt().id(), attempt.id());
    assert_eq!(attempt.status(), Status::Held);
    let owner = attempt.owner().unwrap();
    assert_eq!(owner.initial_job(), "000001/USER/MOCK");
    let debug = format!("{attempt:?} {owner:?}");
    assert!(!debug.contains("USER") && !debug.contains("12345678901234567"));
    let row = held.row();
    assert_eq!(row.get::<String>("DOC#").unwrap(), "12345678901234567.01");
    assert!(row.try_get::<String>("PRIVATE").is_none());
    assert!(!format!("{values:?} {row:?}").contains("12345678901234567"));
    for err in [
        row.get::<i32>("DOC#").unwrap_err(),
        row.try_get::<bool>("DOC#").unwrap().unwrap_err(),
        BTreeMap::<String, bool>::from_row(row).unwrap_err(),
    ] {
        assert!(!format!("{err:?} {err}").contains("12345678901234567"));
        assert!(format!("{err}").contains("lock row conversion failed"));
    }
    peer.release(held, &opening).await;
    assert_eq!(attempt.status(), Status::Closed);
    pool.shutdown().await.unwrap();
    #[cfg(feature = "tracing")]
    assert!(!String::from_utf8_lossy(&logs.lock().unwrap()).contains("12345678901234567"));
}

#[tokio::test]
async fn test_malformed_or_inexact_key_closes_before_reuse() {
    let (pool, [mut peer]) = configured(builder).await;
    let values = key();
    for row in [
        ROW.replace("67.01", "67.02"), // indistinguishable as f64
        ROW.replace("67.01", "67.011"),
        ROW.replace("12345678901234567.01", "null"),
        ROW.replace("12345678901234567.01", r#""12345678901234567.01 ""#),
        ROW.replace("67.01", r#"67.01,"DOC#":12345678901234567.01"#),
        ROW.replace("07 ", "7"),
        ROW.replace("-2", "2"),
        ROW.replace(r#","@TYPE":"A""#, ""),
        ROW.replace('}', r#","EXTRA":"secret"}"#),
    ] {
        let (result, ()) = tokio::join!(pool.acquire_key(&values), async {
            let req = peer.read("prepare_sql_execute").await;
            peer.raw_row(&req, &row).await;
            peer.acknowledge(&req).await;
        });
        assert!(matches!(
            result,
            Err(Error::RecordLock(Failure::NotPositioned))
        ));
    }
    pool.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_explicit_projection_verifies_only_returned_parts() {
    let (pool, [mut peer]) =
        configured(|server| builder(server).projection(LockProjection::columns(["a$b", "seq"])))
            .await;
    let values = key();
    let (result, ()) = tokio::join!(pool.acquire_key(&values), async {
        let req = peer.read("prepare_sql_execute").await;
        peer.raw_row(&req, r#"{"A$B":"ok","SEQ":2}"#).await;
        peer.acknowledge(&req).await;
    });
    assert!(matches!(
        result,
        Err(Error::RecordLock(Failure::NotPositioned))
    ));
    let (held, req) = tokio::join!(pool.acquire_key(&values), async {
        let req = peer.read("prepare_sql_execute").await;
        assert_eq!(
            req["sql"],
            r#"SELECT "A$B", "SEQ" FROM "APP$"."@DOCS" WHERE "COMPANY" = ? AND "DOC#" = ? AND "SEQ" = ? AND "@TYPE" = ? FOR UPDATE"#
        );
        peer.raw_row(&req, r#"{"A$B":"ok","SEQ":-2}"#).await;
        req
    });
    let held = held.unwrap();
    assert_eq!(held.row().get::<String>("A$B").unwrap(), "ok");
    assert!(held.row().try_get::<String>("COMPANY").is_none());
    peer.release(held, &req).await;
    pool.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_legacy_explicit_projection_omits_key() {
    let (pool, [mut peer]) = configured(|server| {
        Pool::builder(server, "TESTLIB", "ITEMS", "K")
            .projection(LockProjection::columns(["STATUS"]))
    })
    .await;
    let (held, req) = tokio::join!(pool.acquire(4), async {
        let req = peer.open(4).await;
        assert_eq!(
            req["sql"],
            r#"SELECT "STATUS" FROM "TESTLIB"."ITEMS" WHERE "K" = ? FOR UPDATE"#
        );
        peer.raw_row(&req, r#"{"STATUS":"ready"}"#).await;
        req
    });
    let held = held.unwrap();
    assert!(held.row().try_get::<i32>("K").is_none());
    peer.release(held, &req).await;
    pool.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_tuple_claim_spans_jobs_open_cancel_hold_and_close() {
    let (pool, [mut a, mut b]) = configured(|server| {
        Pool::builder_with_key(
            server,
            "APP",
            "T",
            [C::fixed_char("ORG", 3), C::decimal("D", 5, 2)],
        )
        .max_jobs(2)
        .max_locks_per_job(1)
    })
    .await;
    let key = [V::character("01"), V::decimal("-0.0")];
    let alias = [V::character("01 "), V::decimal("000.000")];
    let mut pending = Box::pin(pool.acquire_key(&key));
    assert!(poll!(&mut pending).is_pending());
    let (req, first, second) = tokio::select! {
        req=a.read("prepare_sql_execute") => (req,&mut a,&mut b),
        req=b.read("prepare_sql_execute") => (req,&mut b,&mut a),
    };
    assert_eq!(req["parameters"], json!(["01", "0.00"]));
    let duplicate = || async {
        assert!(matches!(
            pool.acquire_key(&alias).await,
            Err(Error::RecordLock(Failure::Duplicate))
        ));
    };
    duplicate().await;
    first.raw_row(&req, r#"{"ORG":"01","D":0}"#).await;
    let held = pending.await.unwrap();
    duplicate().await;
    let other = [V::character("1"), V::decimal("0")];
    let (sibling, opening) = tokio::join!(pool.acquire_key(&other), async {
        let open = second.read("prepare_sql_execute").await;
        assert_eq!(open["parameters"], json!(["1", "0.00"]));
        second.raw_row(&open, r#"{"ORG":"1","D":0}"#).await;
        open
    });
    let sibling = sibling.unwrap();
    let mut close = Box::pin(held.release());
    assert!(poll!(&mut close).is_pending());
    let closing = first.close(&req).await;
    duplicate().await;
    first.send(&closing, json!({"success":true})).await;
    close.await.unwrap();

    let mut late = Box::pin(pool.acquire_key(&alias));
    assert!(poll!(&mut late).is_pending());
    let late_req = first.read("prepare_sql_execute").await;
    drop(late);
    duplicate().await;
    first.raw_row(&late_req, r#"{"ORG":"01","D":0}"#).await;
    let closing = first.close(&late_req).await;
    duplicate().await;
    first.send(&closing, json!({"success":false})).await;
    second.release(sibling, &opening).await;
    assert!(pool.shutdown().await.is_err());
}

#[cfg(feature = "tracing")]
type Logs = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;

#[cfg(feature = "tracing")]
fn capture_logs() -> (Logs, tracing::dispatcher::DefaultGuard) {
    use tracing_subscriber::fmt::format::FmtSpan;

    struct Writer(Logs);
    impl std::io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let logs = Logs::default();
    let capture = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(FmtSpan::FULL)
        .with_target(true)
        .with_writer(move || Writer(capture.clone()))
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}
