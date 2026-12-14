# mapepire

[![CI](https://github.com/MeridianGroupInt/mapepire-rs/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/MeridianGroupInt/mapepire-rs/actions/workflows/ci.yml?query=branch%3Amain)
[![Audit (daily)](https://github.com/MeridianGroupInt/mapepire-rs/actions/workflows/audit-cron.yml/badge.svg)](https://github.com/MeridianGroupInt/mapepire-rs/actions/workflows/audit-cron.yml)
[![deps.rs](https://deps.rs/repo/github/MeridianGroupInt/mapepire-rs/status.svg)](https://deps.rs/repo/github/MeridianGroupInt/mapepire-rs)
[![MSRV](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2FMeridianGroupInt%2Fmapepire-rs%2Fmain%2FCargo.toml&query=%24.package.rust-version&label=MSRV&color=blue)](Cargo.toml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![crates.io](https://img.shields.io/crates/v/mapepire.svg)](https://crates.io/crates/mapepire)
[![docs.rs](https://img.shields.io/docsrs/mapepire)](https://docs.rs/mapepire)

Async Rust client SDK for [Mapepire](https://mapepire-ibmi.github.io/) —
a cloud-friendly access layer for **Db2 for IBM i** that exposes the
database over TLS-secured `WebSockets`.

> **Status:** **1.4.1** — SemVer-stable release on [crates.io](https://crates.io/crates/mapepire).

Sibling SDKs exist for [Node.js](https://github.com/Mapepire-IBMi/mapepire-js),
[Python](https://github.com/Mapepire-IBMi/mapepire-python),
[Java](https://github.com/Mapepire-IBMi/mapepire-java),
[Go](https://github.com/Mapepire-IBMi/mapepire-go),
[PHP](https://github.com/Mapepire-IBMi/mapepire-php), and
[C#/.NET](https://github.com/Mapepire-IBMi/mapepire-csharp). This crate
fills the Rust gap with a parity-first design.

## Quick look

```rust,no_run
use mapepire::{DaemonServer, Pool, TlsConfig};

# async fn example() -> mapepire::Result<()> {
let server = DaemonServer::builder()
    .host("ibmi.example")
    .user("USER")
    .password(std::env::var("MAPEPIRE_PASSWORD").unwrap())
    .tls(TlsConfig::Verified)
    .build()
    .expect("missing required field");

let pool = Pool::builder(server).max_size(8).build().await?;

// One-shot SQL via the routed pool.
let _rows = pool.execute("SELECT 1 FROM SYSIBM.SYSDUMMY1").await?;

// Transactional work via Reserved (BEGIN / DML / COMMIT all on one socket).
let conn = pool.acquire().await?.rollback_on_drop();
conn.execute("BEGIN").await?;
conn.execute_with(
    "UPDATE ORDERS SET STATUS = ? WHERE ID = ?",
    &[serde_json::json!("paid"), serde_json::json!(42)],
).await?;
conn.execute("COMMIT").await?;
# Ok(()) }
```

`Pool::builder(server).max_size(8).build().await?` warms a `deadpool`-backed
connection pool of `Job` handles. `pool.execute(...)` runs one-shot SQL via
the v0.3 §7.3 three-tier routing scan (idle → least-busy → fair-queue).
`pool.acquire()` returns a [`Reserved`] handle that pins one socket for
`BEGIN` / DML / `COMMIT` so the entire transaction lands on the same
connection. The opt-in `.rollback_on_drop()` fires a best-effort `ROLLBACK`
if the handle drops without an explicit `COMMIT` / `ROLLBACK`.

The `password` setter takes ownership of a `String` and immediately moves
it into a zeroizing buffer (`Password`). `DaemonServer` is not `Clone` —
the `Pool::builder` constructor takes `impl Into<Arc<DaemonServer>>` so the
single config is shared across every pooled connection.

### Self-signed IBM i (CN-only) and SSH tunnels

Stock IBM i Mapepire certs are often CN-only (no SAN). Pin the leaf DER
with [`TlsConfig::Ca`] — the default `rustls-tls` backend skips SAN/CN
checks on an exact DER match. If TCP is not the certificate name (laptop
SSH forward), set `connect_address` separately; `host` stays SNI / HTTP
`Host` / the cert name.

```rust,no_run
use mapepire::{DaemonServer, TlsConfig};

# async fn example() -> mapepire::Result<()> {
let der = std::fs::read("daemon.der").expect("leaf DER from out-of-band pin");
let server = DaemonServer::builder()
    .host("ibmi.example")
    .connect_address("127.0.0.1")
    .user("USER")
    .password(std::env::var("MAPEPIRE_PASSWORD").unwrap())
    .tls(TlsConfig::Ca(der))
    .build()
    .expect("missing required field");
# let _ = server;
# Ok(()) }
```

| Situation | What to use |
|---|---|
| Public / webpki-trusted daemon cert | default `rustls-tls` + [`TlsConfig::Verified`] |
| IBM i self-signed, CN-only (no SAN) | default `rustls-tls` + [`TlsConfig::Ca`] (leaf pin). Alternative: `default-features = false, features = ["native-tls"]` (OpenSSL CN fallback). **Never** `insecure-tls` for this. |
| SSH tunnel (`host` ≠ TCP hop) | `host` = certificate / SNI name (`ibmi.example`); `connect_address` = TCP (`127.0.0.1`) |

Obtain the pin bytes out-of-band (admin-provided DER, or `openssl s_client`
plus a fingerprint check). Do not skip verification in production.

### Runnable examples

The [`examples/`](examples/) directory ships six runnable demos covering
the common patterns:

| Example | Demonstrates |
|---|---|
| [`examples/one_shot.rs`](examples/one_shot.rs) | `Pool::builder` → `pool.execute(sql)` → iterate rows |
| [`examples/prepared.rs`](examples/prepared.rs) | `Job::prepare` + `Query::execute_with` reused across calls |
| [`examples/transaction.rs`](examples/transaction.rs) | `pool.acquire().rollback_on_drop()` + v0.4 typed `begin/commit` |
| [`examples/streaming.rs`](examples/streaming.rs) | `Rows::stream_typed::<T>` with a `serde::Deserialize` row struct |
| [`examples/with_tracing.rs`](examples/with_tracing.rs) | `tracing-subscriber` registration + per-execute span output |
| [`examples/cl_command.rs`](examples/cl_command.rs) | `Job::cl(...)` + `ClOutcome` job-log walkthrough |

Each example reads `MAPEPIRE_HOST`, `MAPEPIRE_USER`, and `MAPEPIRE_PASSWORD`
from the environment. [`examples/one_shot.rs`](examples/one_shot.rs) also
honors `MAPEPIRE_CONNECT_ADDRESS` (TCP hop, e.g. `127.0.0.1` through an
SSH tunnel), `MAPEPIRE_PORT`, `MAPEPIRE_PROPS` (JDBC properties string),
and `MAPEPIRE_CA` (path to a DER leaf pin for [`TlsConfig::Ca`]). Run
with `cargo run --example <name>` (or
`cargo run --example with_tracing --features tracing` for the tracing demo).

### Single-connection alternative

If you only need one connection (e.g. a CLI tool or a one-shot script),
`Job::connect` skips the pool entirely:

```rust,no_run
use mapepire::{DaemonServer, Job, TlsConfig};

# async fn example() -> mapepire::Result<()> {
let server = DaemonServer::builder()
    .host("ibmi.example")
    .port(8076)
    .user("USER")
    .password(std::env::var("MAPEPIRE_PASSWORD").unwrap())
    .tls(TlsConfig::Verified)
    .build()
    .expect("missing required field");

let job = Job::connect(&server).await?;
let rows = job.execute("SELECT NAME, COUNT FROM SCHEMA.STATS").await?;
let dynamic = rows.into_dynamic().await?;
for row in dynamic {
    let name: String = row.get("NAME")?;
    let count: i64 = row.get("COUNT")?;
    println!("{name}: {count}");
}
# Ok(()) }
```

`Job::connect` performs the full TCP → TLS → WebSocket Upgrade →
`Connect` handshake and resolves once the daemon confirms the session.
[`Job::version`] may be empty on a live connect (the connect frame often
omits it); call [`Job::server_version`] (`getversion`) for the daemon
version string.

### Stored procedures with text OUT parameters

Use `OutParameter::Text.into()` for each OUT-only `CHAR` or `VARCHAR`
marker. It sends the empty string that allows Mapepire server 2.3.2 to
register the OUT parameter from the procedure metadata. Keep passing
`serde_json::Value::Null` when an IN or INOUT argument is SQL NULL.

```rust,no_run
# async fn example(job: &mapepire::Job) -> mapepire::Result<()> {
use mapepire::OutParameter;
use serde_json::json;

let rows = job
    .execute_with(
        "CALL TESTLIB.OUT_TEXT_REPRO(?, ?, ?)",
        &[json!("hello"), OutParameter::Text.into(), OutParameter::Text.into()],
    )
    .await?;
for out in rows.output_parms() {
    if let Some(value) = &out.value {
        println!("{}: {value}", out.index);
    }
}
# Ok(())
# }
```

### Independently releasable record locks

Use `RecordLockPool` to keep update cursors positioned on individual records
of **one base table with a unique key**. Verify uniqueness and match the
actual column types and widths. Start with a fresh `DaemonServer` without
JDBC properties. The original single-INTEGER builder returns the full row.

```rust,no_run
# async fn edit(server: mapepire::DaemonServer) -> mapepire::Result<()> {
use mapepire::RecordLockPool;
use std::time::Duration;

let locks = RecordLockPool::builder(server, "APP", "ITEMS", "ID")
    .max_jobs(1)
    .max_locks_per_job(2)
    .acquire_timeout(Duration::from_secs(5))
    .release_timeout(Duration::from_secs(5))
    .build()
    .await?;
let first = locks.acquire(1).await?;
let second = locks.acquire(2).await?;
let name: String = first.row().get("NAME")?;
first.release().await?;
second.release().await?;
locks.shutdown().await
# }
```

For a composite key, supply ordered columns and acquire in the same order.
The default `LockProjection::KeysOnly` returns only the key columns.

```rust,no_run
# async fn edit(server: mapepire::DaemonServer) -> mapepire::Result<()> {
use mapepire::{LockColumn, LockValue, RecordLockPool};

let locks = RecordLockPool::builder_with_key(server, "APP", "DOCS", [
    LockColumn::fixed_char("COMPANY", 3),
    LockColumn::decimal("DOC#", 19, 2),
    LockColumn::integer("SEQ"),
    LockColumn::fixed_char("@TYPE", 1),
])
.build()
.await?;
let held = locks.acquire_key(&[
    LockValue::character("007"),
    LockValue::decimal("12345678901234567.01"),
    LockValue::integer(2),
    LockValue::character("A"),
]).await?;
let doc: String = held.row().get("DOC#")?;
held.release().await?;
locks.shutdown().await
# }
```

- Both builders accept `.projection(LockProjection::columns(["A$B", "SEQ"]))`
  to return exactly the named columns. The SDK checks the row shape and
  each projected key. For omitted components it relies on your unique
  predicate and the matching response ID. Verify protection with a competing
  writer. A smaller projection limits exposed data but does not guarantee
  reduced database privileges.
- Use ordinary names matching `[A-Za-z#@$][A-Za-z0-9_#@$]*` up to 128 bytes
  each. The SDK uppercases and quotes each name separately. Duplicate names,
  expressions, caller-supplied quotes and wildcards are rejected.
- Use `i32` for INTEGER. CHAR accepts printable ASCII on a single-byte,
  case-sensitive host with ordinary space padding. Leading spaces and zeros
  are significant. Right spaces are ignored within the declared width.
- DECIMAL accepts plain base-ten text with an optional minus sign. Precision
  is 1–63 and scale is 0–precision. Excess nonzero fractional digits, overflow,
  exponent input, nulls and floats are unsupported. Equivalent scales and
  signed zeros share a claim. **Projected DECIMAL keys are strings** with
  the declared scale. Their original JSON digits are verified exactly.
  Non-key columns retain ordinary query decoding.
- Bad configuration fails before connecting. Invalid keys fail before
  queueing. Lock rows redact debug output and conversion diagnostics.
  Treat values you extract from the row as sensitive.

Each job uses a dedicated TCP connection with read committed isolation,
autocommit off, block criteria 0, prefetch off and lazy close off. An open uses
one bound parameter per key column, `FOR UPDATE` and one row per page. Reading the snapshot
never advances the cursor. Existing queries, reservations and paging defaults
are unchanged.

- The defaults are one eagerly connected job, ten handles per job and five
  seconds for acquisition and release. Size the pool for the number of edits
  you can afford to lose together. The FIFO queue admits one additional batch
  across the pool. A full queue returns `Busy`. Pending, held and closing keys
  return `Duplicate` within this pool.
- Set a bounded host record wait shorter than both deadlines. A blocked open
  can delay a sibling close. After cancellation the owner drains the reply and
  closes the original request. A retry can see `Duplicate` until cleanup finishes.
- Await `release()` for a close acknowledgment. Drop schedules best-effort
  cleanup. Watch `lost()` while editing. On disconnect or an uncertain close,
  discard all affected edits. Keep affected keys unavailable until independent
  clearance. The pool never reconnects or reacquires on your behalf. Rebuilding
  restores capacity without resolving earlier losses.
- A second writer can block on your cursor. Releasing before saving leaves
  a race. A reservation keeps work on one job but cannot guarantee commitment
  control. Check effective settings with a rollback test before relying on a
  transaction. There is no atomic transfer or XA enlistment.

#### Tracking an open through cancellation

Keep the attempt outside the deadline. Only polling the acquisition starts
the clock or queues work. The same pattern works with `acquire_key_tracked`
for ordered keys. A handle from either ordinary or tracked acquisition also
exposes `lock.attempt()` before release.

```rust,no_run
# async fn observe(pool: &mapepire::RecordLockPool) -> (mapepire::Result<()>, mapepire::RecordLockAttempt) {
use mapepire::RecordLockStatus::{Closed, NotSent};
use std::time::Duration;
use tokio::time::timeout;

let (attempt, acquire) = pool.acquire_tracked(42);
let outcome = match timeout(Duration::from_secs(2), acquire).await {
    Ok(Ok(lock)) => lock.release().await,
    Ok(Err(error)) => Err(error),
    Err(_) => Err(mapepire::RecordLockError::Timeout.into()),
};

// Return the evidence even if the caller's cleanup budget expires.
match timeout(Duration::from_secs(10), attempt.settled()).await {
    Ok(NotSent | Closed) => (outcome, attempt),
    _ => (Err(mapepire::RecordLockError::Lost.into()), attempt),
}
# }
```

- `status()` reads the latest state. `Pending` includes unpolled and queued
  work. Cancellation can still prevent dispatch here. `Opening` means the
  owner committed to sending and a grant is possible. `Held` indicates a
  positioned cursor. `Closing` includes queued closes and late-grant cleanup.
- `settled()` waits for a permanent result. `NotSent` rules out dispatch.
  `Closed` requires a resolved open and matching successful close reply on
  its original connection. `Unresolved` means confirmation was lost.
  A wait timeout leaves evidence incomplete. Observation never sends SQL.
- `builder.build_tracked()` returns `(startup, build)` before connection.
  Keep `startup` across failure or cancellation. Check `is_finished()` before
  relying on the list. `owners()` includes each connected slot and any
  temporary blocker. With native wait, `probes()` has one positioned attempt
  per connected slot, including the blocker, in the same order. Setup may
  finish after cancellation. Probe status covers cursors only. Check build
  and shutdown results separately for override or connection failures.
- The SDK retains one state per outstanding attempt and at most one startup
  entry per connection. Clones share state. There is no historical lookup,
  event queue or durable record. Keep your own complete list, including
  pending opens. One closed cursor cannot settle another attempt. Treat any
  missing entry, unobserved outcome or process death as unresolved.

**Independent observation.** Before polling, record `attempt.pool_id()` and
`attempt.id()` under a unique application run ID. IDs are process-local.
The latter becomes the opening request ID on dispatch. The owner binds
before dispatch and remains available after loss. Compare entire owners
to identify siblings, including their pool, slot and connection generation.
A queued request can lack an owner. A healthy independent owner retains
its own evidence.

Use `owner.initial_job()` only with an authorized observer on a separate
connection. The sensitive handshake name is omitted from evidence debug
output. While the connection is known live, match the qualified name to
[`QSYS2.ACTIVE_JOB_INFO`](https://www.ibm.com/docs/en/i/7.5.0?topic=services-active-job-info-table-function).
Record the internal job ID, active time and prestart reuse count privately.
General job identity is visible without special authority. Request detailed
information for active time and reuse, and verify field availability on your
release. Count `HELD` and `WAITING` separately by job, file, member and
record using [`QSYS2.RECORD_LOCK_INFO`](https://www.ibm.com/docs/en/i/7.5.0?topic=services-record-lock-info-view).
The observer needs `*EXECUTE` on the library and `*OBJOPR` and `*READ` on
the file. Validate visibility with a known control.

Reject missing, ambiguous, stale or partial mappings and observation errors.
The host views have no SDK generation token and cannot exclude a future
grant. Neither disconnect, prestart wait (PSRW), a reuse count change,
empty samples nor a replacement pool proves clearance. There is no supported
post-disconnect confirmation for the old connection and all pending opens.
Keep automatic recovery disabled after loss. Require independent confirmation
of termination of the exact job incarnation and account for all affected
requests before considering manual recovery.

**Opt-in native record wait (experimental).** Omit `native_record_wait` to
keep the host's existing setting and ordinary server errors. To opt in,
reserve an existing unique row exclusively for startup checks on the same
base table. Never use a business record. Coordinate concurrent builds that
would contend on the same verification row.

```rust,no_run
# async fn edit(server: mapepire::DaemonServer) -> mapepire::Result<()> {
use mapepire::{LockValue, RecordLockPool};
use std::time::Duration;

// The operator has provisioned ID 0 for verification only.
let locks = RecordLockPool::builder(server, "APP", "ITEMS", "ID")
    .max_jobs(2)
    .max_locks_per_job(2)
    .acquire_timeout(Duration::from_secs(4))
    .release_timeout(Duration::from_secs(5))
    .native_record_wait(Duration::from_secs(1), [LockValue::integer(0)])
    .build()
    .await?;
let held = locks.acquire(1).await?;
held.release().await?;
locks.shutdown().await
# }
```

- Supply one or two whole seconds and the verification key in column order.
  The pool rejects that key in normal use. Both deadlines must exceed the
  wait by at least two seconds. After queueing, an open needs at least the
  wait plus one second remaining for the reply and failed-open close. The
  extra second on release allows a queued sibling close. Slow hosts, networks
  or multiple pending closes can still exhaust these margins.
- With `.max_jobs(2)`, budget for **three** connections during every build.
  A temporary blocker resolves the system name from `QSYS2.SYSTABLES`.
  Each distinct job applies `OVRDBF` with `WAITRCD` and `OVRSCOPE(*JOB)` through
  `QSYS2.QCMDEXC` before opening the table. No file attributes change.
  Grant catalog access, permission to apply and remove the override
  (`DLTOVR`), and authority for the exact positioned query.
- The blocker holds the reserved row while the owners try that same query in
  parallel. Each must return SQL0913 / SQLSTATE 57033 after at least the
  requested wait, within the following second, with cleanup acknowledged.
  This tests observed contention under current conditions. It cannot read
  back an exact host setting or guarantee future timing. Every handshake,
  setup step and cleanup has its own timeout. Allow time for all connections
  and at least one native wait before admission.
- A missing row, rejected command or ineffective override fails the build
  (`NativeWaitUnverified`). The SDK releases the blocker, drains late grants
  and removes acknowledged overrides. Uncertain cleanup reports `Lost`.
  After admission, `Contended` means Db2 reported that conflict and the
  failed open was closed. It does not identify a specific blocker.
  `Timeout` is a client deadline or insufficient dispatch budget. A native
  request can still be pending. Await `shutdown()` for acknowledged closes
  and override removal on healthy jobs. After loss, check native clearance
  independently before recovery. Rebuilding repeats verification.

On IBM i 7.5 with Mapepire 2.5.1 and a 60-second file wait, a shared job
without the option timed out at 4.002 s. Control release reported loss after
5.001 s and an observer first saw clearance at 63.222 s. With a one-second
override, three fresh shared pools reported contention in 1.240–1.266 s.
Control release requested 350 ms into the open took 951–979 ms while the
competitor stayed active for over 11 s. Independent reacquisition, owner reuse
and shutdown succeeded. With separate owners the control closed in 63 ms.
A direct same-file comparison measured 1.150 s on the configured job and
63.015 s on an untouched job. Repeat these tests under your application
profile and expected load.

#### Cleanup observations on disposable IBM i tables

An independent connection observed an INTEGER key and two ordered keys
with two or four alternating CHAR and DECIMAL columns. Each layout passed
startup with two owners and a blocker. Both waiting probes and the held
blocker matched their connections. All three closed. A missing verification
row failed startup with one `Closed` and two `NotSent` results.

| Live case | Observations across the three layouts |
| --- | --- |
| Healthy close | Two acknowledged closes, shutdown and zero owner requests by 518–708 ms. A new pool reverified and closed both records. Reused job names had fresh pool, connection and attempt IDs. |
| Cancel or time out, then grant | With a verified two-second wait, cancellation occurred at 236–474 ms. With a 60-second file wait and no override, timeout occurred at 4.001–4.003 s. In each case the test deliberately paused the client runtime, confirmed a waiting request, released the competitor and observed the late grant on the original job. After resume, that open and a sibling with a dropped release future both reached `Closed` within 214 ms. |
| Exhaust cleanup budget | With the 60-second file wait, the attempt was still `Opening` at caller timeout. It became `Unresolved` at 9.002 s while the observer still saw `WAITING`. The other owner held and released its cursor. Shutdown reported loss. Three later empty samples left the result unchanged. |
| Exit without destructors | With only held cursors, owner requests disappeared within 400 ms. With an open pending, one held and one waiting request were still visible 222–296 ms after exit. Both disappeared within 939 ms of unblocking. No automatic retry ran. |

Across six abrupt exits, 12 checks per case over 9.4–10.5 seconds each
found the same internal job ID and start time, zero remaining owner
requests and the expected observer control. Some samples showed PSRW
or a higher reuse count. There were no observed job endings or observer
errors in those 72 checks. An earlier incomplete late-grant trial was
repeated on a fresh table and excluded from the timings. A final independent
check found none of the 22 disposable tables or their requests remaining.
These timings describe one environment and establish no deadline guarantee.
The offline TLS tests separately simulate stale replies, dropped close
acknowledgments and transport loss.

**Host validation.** On IBM i 7.5 with Mapepire 2.5.1, SQL and native writers
verified selective release with up to 20 held cursors on one job. This is a
single-host observation. Driver settings, commitment control and cursor
behavior can affect protection. Verify your deployment before relying on it.

| Strategy | Observed behavior and limits |
| --- | --- |
| Separate reserved jobs | Two locks on two jobs. Prefer this when edits need independent transaction boundaries or the host cannot demonstrate selective release. Verify rollback first. Default writes survived rollback and SQL `BEGIN` was rejected in the probe. |
| Positioned cursors | Verified 2, 10 and 20 locks sharing a job. Explicit true autocommit lost protection. Paging to EOF released locks under defaults, while lazy close could retain them. Use the dedicated profile and explicit close. |
| Transaction-scoped XA | Unverified. Would require upstream support for authenticated branch association, deadlines, a transaction manager and recovery of detached work. |

The tests used a one-second host wait. The deployed driver build, cursor
metadata, PTF levels and exact daemon commit were unavailable. Independent
native-writer, cancellation, 20-handle and disconnect trials used an external
harness. Composite-key checks covered key-only and custom projections,
including exact DECIMAL(19,2) values beyond the precision of a double and
DECIMAL(63,31) extrema.

**Application access.** Test the exact `SELECT … FOR UPDATE` statement
under the application profile. Selecting fewer columns only limits the data
returned. Do not infer a minimum set of grants from a successful test using
the table owner.

Run the opt-in checks only on a test system. Set `MAPEPIRE_HOST`,
`MAPEPIRE_USER`, `MAPEPIRE_PASSWORD` and `MAPEPIRE_LOCK_TEST_SCHEMA` to use a
dedicated, journaled scratch library. Optional connection settings are
`MAPEPIRE_CA` (DER), `MAPEPIRE_CONNECT_ADDRESS` and `MAPEPIRE_PORT`. The four
ignored tests create and drop five disposable tables in total. The test
profile needs authority to create, populate, read, update and drop those
tables, run `CHGPF` through `QSYS2.QCMDEXC` to set record waits, and query
`QSYS2.OBJECT_STATISTICS` and `QSYS2.RECORD_LOCK_INFO` for the fixtures.
The native-wait test leaves the file wait unchanged and needs the override
and catalog permissions above instead of `CHGPF`. It uses a synthetic reserved
key, one or two owners, a temporary blocker, an observer and a competitor.
Keep setup and observation privileges separate from application access.
The tests check competing SQL updates in both release orders. An interrupted
run may leave scratch tables. Separately verify native writers on your host.

```sh
cargo test --test live_record_locks -- --ignored
```

## Cargo features

| Feature | Default | Purpose |
|---|---|---|
| `rustls-tls` | **on** | Default `rustls` backend (enables `rustls-ring`). [`TlsConfig::Ca`] is a leaf pin (SAN skipped on exact DER match). |
| `rustls-ring` | off (via `rustls-tls`) | Pure-Rust TLS via `rustls` with the `ring` `CryptoProvider`. |
| `rustls-aws-lc-rs` | off | `rustls` TLS with the `aws-lc-rs` `CryptoProvider` (pair with `default-features = false` to omit `ring`). |
| `native-tls` | off | OS-platform TLS via `native-tls` (OpenSSL CN fallback for CN-only IBM i certs) |
| `insecure-tls` | off | Compile-time gate for `TlsConfig::Insecure` (skip server-cert validation; **never use in production** — CN-only IBM i certs use [`TlsConfig::Ca`], not this) |
| `serde-config` | off | `DaemonServerSpec` DTO for loading from config files (TOML/YAML/JSON via consumer's choice of parser) |
| `tracing` | off | [`tracing`](https://docs.rs/tracing) span instrumentation on every public dispatch entry point (`Job::execute`, `Pool::execute`, `Reserved::*`). Per-pool [`ParameterLogging`](https://docs.rs/mapepire/latest/mapepire/enum.ParameterLogging.html) governs whether parameter values appear on spans. |
| `metrics` | off | [`metrics`](https://docs.rs/metrics) facade integration. Counters / gauges / histograms documented at [`mapepire::observability`](https://docs.rs/mapepire/latest/mapepire/observability/index.html). |

A `compile_error!` guard fires when none of `rustls-tls`, `rustls-ring`,
`rustls-aws-lc-rs`, or `native-tls` is enabled — disabling default features
requires an explicit alternate TLS backend selection.

## Observability (optional)

Enable `tracing` and/or `metrics` features for production observability:

```toml
[dependencies]
mapepire = { version = "1.4.1", features = ["rustls-tls", "tracing", "metrics"] }
tracing-subscriber = "0.3"
metrics-exporter-prometheus = "0.19"
```

```rust,ignore
# fn install() -> Result<(), Box<dyn std::error::Error>> {
// Tracing — fmt subscriber to stderr.
tracing_subscriber::fmt::init();

// Metrics — Prometheus exporter on :9000/metrics.
metrics_exporter_prometheus::PrometheusBuilder::new().install()?;
# Ok(()) }
```

Use a recorder that depends on `metrics` 0.25.

Once installed, every `Job::execute` / `Pool::execute` / `Pool::acquire` /
`Reserved::*` call emits the relevant spans and metrics. Both features are
zero-cost when disabled.

The metric-name contract is documented at
[`mapepire::observability`](https://docs.rs/mapepire/latest/mapepire/observability/index.html)
and is **SemVer-stable** — names won't be renamed without a major bump.

## Roadmap

- **v0.1** — protocol foundation (done).
- **v0.2** — transport, `Job::connect`, integration tests (done).
- **v0.3** — `Pool` with `deadpool`, `Reserved` for transactions, public
  `Executor` / `FromRow` traits, diagnostic methods carried over from
  v0.2 (done).
- **v0.4** — `tracing` and `metrics` feature flags; `idle_timeout`
  enforcement; `rollback_on_drop` tightened to only-if-in-tx;
  registry-backed routing fast path (done).
- **v0.5** — MSRV 1.88; `Request` Debug redacts credentials (done).
- **v0.6** — live Mapepire handshake: `/db/` + HTTP Basic, untagged
  responses, rustls `ring`, [`TlsConfig::Ca`] leaf pin, `connect_address`
  (done).
- **v0.7** — live dialect leftovers: `ClOutcome`, `rows: 100`, terse
  array rows, CALL/OUT `output_parms`, `FILE`/`IN_MEM` trace dest,
  sqlmore paging, gettracedata, dove `vedata`, one-shot `execute_sets`
  (done).
- **v1.0.0-rc.1** — public API freeze versus 0.7.2 (done).
- **v1.0.0** — first SemVer-stable crates.io release (`rustls-aws-lc-rs`, pool & transaction hardening, patched security floors); real-IBM-i CI still later.
- **v1.1.0** — independently releasable record locks on dedicated Db2 jobs.
- **v1.2.0** — composite record keys, column projections and improved JSON floating-point round trips.
- **v1.3.0** — experimental job-scoped record waits verified on a reserved row before pool startup.
- **v1.4.0** — track record-lock owners and cleanup across cancellation, timeout and connection loss.
- **v1.4.1** — close one-shot prepared statements after use to prevent statement exhaustion on long-lived jobs.

## Documentation

- [`AGENTS.md`](AGENTS.md) — contributor and AI-assistant guide
  (architecture, coding standards, security invariants, MSRV policy)
- [`CONTRIBUTING.md`](CONTRIBUTING.md) — how to open a PR
- [`SECURITY.md`](SECURITY.md) — vulnerability reporting
- `Makefile` — `make help` lists all dev tasks

## License

Dual-licensed under either of:

- [MIT license](LICENSE-MIT) ([https://opensource.org/licenses/MIT](https://opensource.org/licenses/MIT))
- [Apache License, Version 2.0](LICENSE-APACHE) ([https://www.apache.org/licenses/LICENSE-2.0](https://www.apache.org/licenses/LICENSE-2.0))

at your option. By contributing, you agree your contribution will be
dual-licensed as above.
