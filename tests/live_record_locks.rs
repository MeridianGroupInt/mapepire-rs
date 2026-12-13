//! Opt-in Db2 for i smoke test. See the README for fixture privileges.
//! Do not print the connection profile or server error payloads on failure.

use std::env::var;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mapepire::{DaemonServer, Error, Job, RecordLockPool, TlsConfig};

type Probe<T> = Result<T, Box<dyn std::error::Error>>;

fn server() -> Probe<DaemonServer> {
    let tls = match std::env::var_os("MAPEPIRE_CA") {
        Some(path) => TlsConfig::Ca(std::fs::read(path)?),
        None => TlsConfig::Verified,
    };
    let mut builder = DaemonServer::builder()
        .host(var("MAPEPIRE_HOST")?)
        .user(var("MAPEPIRE_USER")?)
        .password(var("MAPEPIRE_PASSWORD")?)
        .tls(tls);
    if let Ok(port) = var("MAPEPIRE_PORT") {
        builder = builder.port(port.parse()?);
    }
    if let Ok(address) = var("MAPEPIRE_CONNECT_ADDRESS") {
        builder = builder.connect_address(address);
    }
    Ok(builder.build()?)
}

async fn exercise(observer: &Job, schema: &str, table: &str) -> Probe<()> {
    let target = format!("{schema}.{table}");
    observer
        .execute(&format!(
            "CALL QSYS2.QCMDEXC('CHGPF FILE({schema}/{table}) WAITRCD(1)')"
        ))
        .await?;
    let journal = format!(
        "SELECT 1 FROM TABLE(QSYS2.OBJECT_STATISTICS('{schema}','*FILE','{table}')) AS F WHERE JOURNALED='YES'"
    );
    if observer.execute(&journal).await?.first_page_len() != 1 {
        return Err("journal unavailable".into());
    }
    observer
        .execute(&format!("INSERT INTO {target} VALUES (1,0),(2,0),(3,0)"))
        .await?;
    let check = format!(
        "SELECT COUNT(*) AS N, COUNT(DISTINCT JOB_NAME) AS J FROM QSYS2.RECORD_LOCK_INFO WHERE SYSTEM_TABLE_SCHEMA='{schema}' AND SYSTEM_TABLE_NAME='{table}' AND LOCK_STATUS='HELD' AND LOCK_STATE='UPDATE'"
    );
    let writer = Job::connect(&server()?).await?;
    let pool = RecordLockPool::builder(server()?, schema, table, "K")
        .max_locks_per_job(2)
        .build()
        .await?;
    let update = |key: i32| format!("UPDATE {target} SET V=V+1 WHERE K={key}");
    for (first, second) in [(1, 2), (2, 1)] {
        let a = pool.acquire(first).await?;
        let b = pool.acquire(second).await?;
        let rows = observer.execute(&check).await?.into_dynamic().await?;
        let row = rows.first().ok_or("missing observation")?;
        if row.get::<i64>("N")? != 2 || row.get::<i64>("J")? != 1 {
            return Err("expected two locks on one job".into());
        }
        for key in [first, second] {
            blocked(&writer, &update(key)).await?;
        }
        writable(&writer, &update(3)).await?;
        a.release().await?;
        writable(&writer, &update(first)).await?;
        blocked(&writer, &update(second)).await?;
        b.release().await?;
        writable(&writer, &update(second)).await?;
    }
    pool.shutdown().await?;
    Ok(())
}

async fn blocked(job: &Job, sql: &str) -> Probe<()> {
    match job.execute(sql).await {
        Err(Error::Server(e))
            if e.sqlcode == Some(-913) || e.sqlstate.as_deref() == Some("57033") =>
        {
            Ok(())
        }
        _ => Err("expected a lock conflict".into()),
    }
}

async fn writable(job: &Job, sql: &str) -> Probe<()> {
    if job.execute(sql).await?.update_count() != Some(1) {
        return Err("expected one changed record".into());
    }
    Ok(())
}

async fn probe() -> Probe<()> {
    let schema = var("MAPEPIRE_LOCK_TEST_SCHEMA")?.to_ascii_uppercase();
    if schema.len() > 10
        || !schema.starts_with(|c: char| c.is_ascii_alphabetic())
        || !schema
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err("invalid scratch schema".into());
    }
    let table = format!(
        "L{:08X}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_nanos()
    );
    let observer = Job::connect(&server()?).await?;
    observer
        .execute(&format!(
            "CREATE TABLE {schema}.{table} (K INTEGER NOT NULL PRIMARY KEY, V INTEGER NOT NULL)"
        ))
        .await?;
    // Only drop after our own CREATE succeeded, including on a probe failure.
    let result = tokio::time::timeout(
        Duration::from_secs(90),
        exercise(&observer, &schema, &table),
    )
    .await;
    if observer
        .execute(&format!("DROP TABLE {schema}.{table}"))
        .await
        .is_err()
    {
        panic!("Check the scratch library for leftover fixture {table}");
    }
    result??;
    Ok(())
}

#[tokio::test]
#[ignore = "creates and drops a disposable table on an authorized IBM i test system"]
async fn test_independent_record_locks() {
    assert!(
        probe().await.is_ok(),
        "record-lock probe failed (details redacted)"
    );
}
