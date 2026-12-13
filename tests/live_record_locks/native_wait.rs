//! Exercise a shared owner while another job holds the contended record.
//! Keep the file's normal wait so a missing job override is observable.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mapepire::{Error, Job, LockValue, RecordLockError, RecordLockPool};

use super::{Probe, drop_fixture, scratch_schema, server};

const ACQUIRE: Duration = Duration::from_secs(4);
const RELEASE: Duration = Duration::from_secs(5);

async fn file_wait(observer: &Job, schema: &str, table: &str) -> Probe<i64> {
    let sql = format!(
        "SELECT MAXIMUM_RECORD_WAIT_TIME AS W FROM QSYS2.SYSFILES
         WHERE SYSTEM_TABLE_SCHEMA='{schema}' AND SYSTEM_TABLE_NAME='{table}'"
    );
    let rows = observer.execute(&sql).await?.into_dynamic().await?;
    Ok(rows.first().ok_or("missing file")?.get("W")?)
}

async fn wait_for_contention(observer: &Job, filter: &str, shared: bool) -> Probe<()> {
    // Two held records and a waiter. The competitor owns one held record.
    // Only in the shared case should the waiter also own the control.
    let sql = format!(
        "SELECT COUNT(*) AS N, COUNT(DISTINCT JOB_NAME) AS J,
         COUNT(CASE WHEN LOCK_STATUS='WAITING' THEN 1 END) AS W
         FROM QSYS2.RECORD_LOCK_INFO WHERE {filter}"
    );
    loop {
        let rows = observer.execute(&sql).await?.into_dynamic().await?;
        let row = rows.first().ok_or("missing lock counts")?;
        if row.get::<i64>("W")? == 1 && row.get::<i64>("N")? == 3 {
            if row.get::<i64>("J")? != if shared { 2 } else { 3 } {
                return Err("unexpected job count".into());
            }
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn run_case(observer: &Job, schema: &str, table: &str, jobs: usize) -> Probe<()> {
    let filter = format!(
        "SYSTEM_TABLE_SCHEMA='{schema}' AND SYSTEM_TABLE_NAME='{table}' AND LOCK_STATE='UPDATE'"
    );
    let pool = RecordLockPool::builder(server()?, schema, table, "K")
        .max_jobs(jobs)
        .max_locks_per_job(2 / jobs)
        .acquire_timeout(ACQUIRE)
        .release_timeout(RELEASE)
        .native_record_wait(Duration::from_secs(1), [LockValue::integer(0)])
        .build()
        .await?;
    if !matches!(
        pool.acquire(0).await,
        Err(Error::RecordLock(RecordLockError::InvalidKey))
    ) {
        return Err("verification row was available for ordinary use".into());
    }
    let competitor = RecordLockPool::builder(server()?, schema, table, "K")
        .max_locks_per_job(2)
        .build()
        .await?;
    let target = competitor.acquire(2).await?;
    let control = pool.acquire(1).await?;
    let started = tokio::time::Instant::now();
    let release = async {
        tokio::time::timeout(ACQUIRE, wait_for_contention(observer, &filter, jobs == 1)).await??;
        control.release().await?;
        competitor.acquire(1).await?.release().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (contended, released) = tokio::join!(pool.acquire(2), release);
    released?;
    if !matches!(
        contended,
        Err(Error::RecordLock(RecordLockError::Contended))
    ) {
        return Err("missing confirmed host contention".into());
    }
    pool.acquire(1).await?.release().await?;
    pool.shutdown().await?;

    // Observe the competitor past both client deadlines. No waiter or
    // sibling hold may survive the SDK pool's acknowledged shutdown.
    tokio::time::sleep_until(started + ACQUIRE + RELEASE).await;
    let check = format!("SELECT LOCK_STATUS AS S FROM QSYS2.RECORD_LOCK_INFO WHERE {filter}");
    let rows = observer.execute(&check).await?.into_dynamic().await?;
    if rows.len() != 1 || rows[0].get::<String>("S")?.trim() != "HELD" || target.is_lost() {
        return Err("expected only the competitor's lock".into());
    }
    target.release().await?;
    competitor.shutdown().await?;
    if observer.execute(&check).await?.first_page_len() != 0 {
        return Err("lock remained after shutdown".into());
    }
    Ok(())
}

async fn exercise(observer: &Job, schema: &str, table: &str) -> Probe<()> {
    let wait = file_wait(observer, schema, table).await?;
    if wait <= 9 {
        return Err("fixture requires a record wait exceeding both deadlines combined".into());
    }
    super::check_journal(observer, schema, table).await?;
    observer
        .execute(&format!(
            "INSERT INTO {schema}.{table} VALUES (0,0),(1,0),(2,0)"
        ))
        .await?;
    for jobs in [1, 2] {
        run_case(observer, schema, table, jobs).await?;
        if file_wait(observer, schema, table).await? != wait {
            return Err("file wait changed".into());
        }
    }
    Ok(())
}

async fn probe() -> Probe<()> {
    let schema = scratch_schema()?;
    let table = format!(
        "W{:08X}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_nanos()
    );
    let observer = Job::connect(&server()?).await?;
    observer
        .execute(&format!(
            "CREATE TABLE {schema}.{table} (K INTEGER NOT NULL PRIMARY KEY, V INTEGER NOT NULL)"
        ))
        .await?;
    let result = tokio::time::timeout(
        Duration::from_secs(120),
        exercise(&observer, &schema, &table),
    )
    .await;
    drop_fixture(&observer, &schema, &table).await;
    result??;
    Ok(())
}

#[tokio::test]
#[ignore = "creates and drops a disposable table and verifies job-scoped record waits on IBM i"]
async fn test_verified_native_record_wait() {
    assert!(
        probe().await.is_ok(),
        "native wait probe failed (details redacted)"
    );
}
