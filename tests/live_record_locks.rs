//! Opt-in Db2 for i smoke test. See the README for fixture privileges.
//! Do not print the connection profile or server error payloads on failure.

#[path = "live_record_locks/native_wait.rs"]
mod native_wait;

use std::env::var;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mapepire::{
    DaemonServer, Error, Job, LockColumn, LockProjection, LockValue, RecordLockPool, TlsConfig,
};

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

async fn prepare_fixture(observer: &Job, schema: &str, table: &str) -> Probe<()> {
    observer
        .execute(&format!(
            "CALL QSYS2.QCMDEXC('CHGPF FILE({schema}/{table}) WAITRCD(1)')"
        ))
        .await?;
    check_journal(observer, schema, table).await
}

async fn check_journal(observer: &Job, schema: &str, table: &str) -> Probe<()> {
    let journal = format!(
        "SELECT 1 FROM TABLE(QSYS2.OBJECT_STATISTICS('{schema}','*FILE','{table}')) AS F WHERE JOURNALED='YES'"
    );
    if observer.execute(&journal).await?.first_page_len() != 1 {
        return Err("journal unavailable".into());
    }
    Ok(())
}

async fn check_pair(observer: &Job, schema: &str, table: &str) -> Probe<()> {
    let check = format!(
        "SELECT COUNT(*) AS N, COUNT(DISTINCT JOB_NAME) AS J FROM QSYS2.RECORD_LOCK_INFO WHERE SYSTEM_TABLE_SCHEMA='{schema}' AND SYSTEM_TABLE_NAME='{table}' AND LOCK_STATUS='HELD' AND LOCK_STATE='UPDATE'"
    );
    let rows = observer.execute(&check).await?.into_dynamic().await?;
    let row = rows.first().ok_or("missing observation")?;
    if row.get::<i64>("N")? != 2 || row.get::<i64>("J")? != 1 {
        return Err("expected two locks on one job".into());
    }
    Ok(())
}

async fn exercise(observer: &Job, schema: &str, table: &str) -> Probe<()> {
    let target = format!("{schema}.{table}");
    prepare_fixture(observer, schema, table).await?;
    observer
        .execute(&format!("INSERT INTO {target} VALUES (1,0),(2,0),(3,0)"))
        .await?;
    let writer = Job::connect(&server()?).await?;
    let pool = RecordLockPool::builder(server()?, schema, table, "K")
        .max_locks_per_job(2)
        .build()
        .await?;
    let update = |key: i32| format!("UPDATE {target} SET V=V+1 WHERE K={key}");
    for (first, second) in [(1, 2), (2, 1)] {
        let a = pool.acquire(first).await?;
        let b = pool.acquire(second).await?;
        check_pair(observer, schema, table).await?;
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

fn scratch_schema() -> Probe<String> {
    let schema = var("MAPEPIRE_LOCK_TEST_SCHEMA")?.to_ascii_uppercase();
    if schema.len() > 10
        || !schema.starts_with(|c: char| c.is_ascii_alphabetic())
        || !schema
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err("invalid scratch schema".into());
    }
    Ok(schema)
}

async fn drop_fixture(observer: &Job, schema: &str, table: &str) {
    if observer
        .execute(&format!("DROP TABLE {schema}.{table}"))
        .await
        .is_err()
    {
        panic!("Check the scratch library for leftover fixture {table}");
    }
}

async fn probe() -> Probe<()> {
    let schema = scratch_schema()?;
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
    drop_fixture(&observer, &schema, &table).await;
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

/// Synthetic adjacent DECIMAL values cannot be distinguished by f64.
const DOC: &str = "12345678901234567.01";
const NEIGHBOR: &str = "12345678901234567.02";

fn parts(company: &str, document: &str, four: bool) -> Vec<LockValue> {
    let mut key = vec![LockValue::character(company), LockValue::decimal(document)];
    if four {
        key.extend([LockValue::integer(1), LockValue::character("A")]);
    }
    key
}

fn check_projection(
    row: &mapepire::Row,
    company: &str,
    expected: i32,
    keys_only: bool,
    four: bool,
) -> Probe<()> {
    if row.try_get::<String>("CANARY").is_some() {
        return Err("excluded column returned".into());
    }
    if keys_only {
        if row.get::<String>("COMPANY")? != company
            || row.get::<String>("DOC#")? != DOC
            || row.try_get::<i32>("A$B").is_some()
            || (four
                && (row.get::<i32>("SEQ")? != 1 || row.get::<String>("@TYPE")?.trim_end() != "A"))
        {
            return Err("incorrect key projection".into());
        }
    } else if row.get::<i32>("A$B")? != expected
        || ["COMPANY", "DOC#", "SEQ", "@TYPE"]
            .iter()
            .any(|name| row.try_get::<serde_json::Value>(name).is_some())
    {
        return Err("incorrect custom projection".into());
    }
    Ok(())
}

async fn composite_case(observer: &Job, schema: &str, table: &str, four: bool) -> Probe<()> {
    let target = format!("{schema}.{table}");
    prepare_fixture(observer, schema, table).await?;
    observer
        .execute(&format!(
            "INSERT INTO {target} VALUES
            ('007',{DOC},1,'A',7,'excluded'),
            ('008',{DOC},1,'A',8,'excluded'),
            ('007',{NEIGHBOR},1,'A',9,'excluded')"
        ))
        .await?;
    if four {
        observer
            .execute(&format!(
                "INSERT INTO {target} VALUES
                ('007',{DOC},2,'A',10,'excluded'),
                ('007',{DOC},1,'B',11,'excluded')"
            ))
            .await?;
    }
    let mut columns = vec![
        LockColumn::fixed_char("COMPANY", 3),
        LockColumn::decimal("DOC#", 19, 2),
    ];
    if four {
        columns.extend([
            LockColumn::integer("SEQ"),
            LockColumn::fixed_char("@TYPE", 2),
        ]);
    }
    let writer = Job::connect(&server()?).await?;
    let update = |company: &str, document: &str, seq: i32, kind: &str| {
        format!(
            r#"UPDATE {target} SET "A$B"="A$B"+1
                WHERE COMPANY='{company}' AND "DOC#"={document} AND SEQ={seq} AND "@TYPE"='{kind}'"#
        )
    };
    // Reverse the release order for the projection that omits every key.
    let (first, second) = ("007", "008");
    for keys_only in [true, false] {
        let projection = if keys_only {
            LockProjection::KeysOnly
        } else {
            LockProjection::columns(["A$B"])
        };
        let pool = RecordLockPool::builder_with_key(server()?, schema, table, columns.clone())
            .projection(projection)
            .max_locks_per_job(2)
            .build()
            .await?;
        let a = pool.acquire_key(&parts(first, DOC, four)).await?;
        let b = pool.acquire_key(&parts(second, DOC, four)).await?;
        // The first pass increments each company’s original value once.
        check_projection(a.row(), first, 8, keys_only, four)?;
        check_projection(b.row(), second, 9, keys_only, four)?;
        check_pair(observer, schema, table).await?;
        let first_sql = update(first, DOC, 1, "A");
        let second_sql = update(second, DOC, 1, "A");
        blocked(&writer, &first_sql).await?;
        blocked(&writer, &second_sql).await?;
        writable(&writer, &update("007", NEIGHBOR, 1, "A")).await?;
        if four {
            writable(&writer, &update("007", DOC, 2, "A")).await?;
            writable(&writer, &update("007", DOC, 1, "B")).await?;
        }
        let (a, b, first_sql, second_sql) = if keys_only {
            (a, b, first_sql, second_sql)
        } else {
            (b, a, second_sql, first_sql)
        };
        a.release().await?;
        writable(&writer, &first_sql).await?;
        blocked(&writer, &second_sql).await?;
        b.release().await?;
        writable(&writer, &second_sql).await?;
        pool.acquire_key(&parts(first, DOC, four))
            .await?
            .release()
            .await?;
        pool.shutdown().await?;
    }
    Ok(())
}

async fn composite_probe(four: bool) -> Probe<()> {
    let schema = scratch_schema()?;
    let table = format!(
        "K{:08X}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_nanos()
    );
    let observer = Job::connect(&server()?).await?;
    let suffix = if four { r#", SEQ, "@TYPE""# } else { "" };
    observer
        .execute(&format!(
            r#"CREATE TABLE {schema}.{table} (
            COMPANY CHAR(3) NOT NULL, "DOC#" DECIMAL(19,2) NOT NULL,
            SEQ INTEGER NOT NULL, "@TYPE" CHAR(2) NOT NULL,
            "A$B" INTEGER NOT NULL, CANARY VARCHAR(32),
            PRIMARY KEY(COMPANY, "DOC#"{suffix}))"#
        ))
        .await?;
    let result = tokio::time::timeout(
        Duration::from_secs(120),
        composite_case(&observer, &schema, &table, four),
    )
    .await;
    drop_fixture(&observer, &schema, &table).await;
    result??;
    Ok(())
}

#[tokio::test]
#[ignore = "creates and drops two synthetic keyed tables on an authorized IBM i test system"]
async fn test_composite_record_locks() {
    for four in [false, true] {
        assert!(
            composite_probe(four).await.is_ok(),
            "composite lock probe failed (details redacted)"
        );
    }
}

async fn decimal_case(observer: &Job, schema: &str, table: &str) -> Probe<()> {
    prepare_fixture(observer, schema, table).await?;
    let writer = Job::connect(&server()?).await?;
    let pool = RecordLockPool::builder_with_key(
        server()?,
        schema,
        table,
        [LockColumn::decimal("D", 63, 31)],
    )
    .build()
    .await?;
    let max = format!("{}.{}", "9".repeat(32), "9".repeat(31));
    for value in [
        format!("-{max}"),
        max,
        format!("0.{}1", "0".repeat(30)),
        format!("0.{}", "0".repeat(31)),
    ] {
        let exact = format!("CAST('{value}' AS DECIMAL(63,31))");
        observer
            .execute(&format!("INSERT INTO {schema}.{table} VALUES({exact},0)"))
            .await?;
        let lock = pool.acquire_key(&[LockValue::decimal(&value)]).await?;
        if lock.row().get::<String>("D")? != value {
            return Err("incorrect decimal projection".into());
        }
        let sql = format!("UPDATE {schema}.{table} SET V=V+1 WHERE D={exact}");
        blocked(&writer, &sql).await?;
        lock.release().await?;
        writable(&writer, &sql).await?;
    }
    pool.shutdown().await?;
    Ok(())
}

async fn decimal_probe() -> Probe<()> {
    let schema = scratch_schema()?;
    let table = format!(
        "D{:08X}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_nanos()
    );
    let observer = Job::connect(&server()?).await?;
    observer
        .execute(&format!(
            "CREATE TABLE {schema}.{table} (
            D DECIMAL(63,31) NOT NULL PRIMARY KEY, V INTEGER NOT NULL)"
        ))
        .await?;
    let result = tokio::time::timeout(
        Duration::from_secs(90),
        decimal_case(&observer, &schema, &table),
    )
    .await;
    drop_fixture(&observer, &schema, &table).await;
    result??;
    Ok(())
}

#[tokio::test]
#[ignore = "creates and drops a disposable precision-boundary fixture on an authorized IBM i test system"]
async fn test_decimal_lock_bounds() {
    assert!(
        decimal_probe().await.is_ok(),
        "decimal lock probe failed (details redacted)"
    );
}
