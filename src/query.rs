//! Prepared-statement handle (`Query`) + result-set types (`Rows`, `Row`).
//!
//! Entry points (`Job::prepare`, `Job::execute`) were added in Task 13.
//! Paging via `sqlmore` and row-level access land in Task 16.

use std::sync::Arc;

use crate::error::{DecodeError, Error, ProtocolError};
use crate::protocol::{
    IdAllocator, ParameterDetail, ParameterResult, QueryResult, Request, Response,
};
use crate::transport::DispatcherHandle;

/// Options for [`crate::Job::execute_opts`] / [`Query::execute_with_opts`].
///
/// `rows` is the first-page size sent on `sql` / `prepare_sql_execute` /
/// `execute`. [`ExecuteOptions::rows`] `None` uses
/// [`ExecuteOptions::DEFAULT_ROWS`] (100, matching mapepire-js). `Some(0)`
/// is rejected before a request is sent.
///
/// `terse` is `false` by default (object rows). `true` sends `terse: true`
/// so the daemon returns array-shaped rows; decode names cells from
/// `metadata.columns`.
///
/// # Example
///
/// ```
/// use mapepire::ExecuteOptions;
///
/// let opts = ExecuteOptions {
///     rows: Some(50),
///     terse: false,
/// };
/// assert_eq!(opts.resolved_rows().expect("non-zero"), 50);
///
/// let err = ExecuteOptions {
///     rows: Some(0),
///     terse: false,
/// }
/// .resolved_rows()
/// .expect_err("zero page size");
/// assert!(matches!(err, mapepire::Error::Protocol(_)));
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecuteOptions {
    /// First-page size. `None` means the crate default of 100.
    pub rows: Option<u32>,
    /// Request terse array-shaped rows (`data` as JSON arrays).
    ///
    /// `false` (default) omits the field so the daemon returns object rows.
    pub terse: bool,
}

impl ExecuteOptions {
    /// mapepire-js `rowsToFetch` default, sent whenever [`Self::rows`] is
    /// `None`. PROTOCOL.md's daemon default of 1000 applies only when the
    /// client omits `rows`; this crate always sends a positive page size.
    pub const DEFAULT_ROWS: u32 = 100;

    /// Page size that will be sent on the wire.
    ///
    /// # Errors
    ///
    /// [`Error::Protocol`] with [`ProtocolError::ZeroPageSize`] when
    /// [`Self::rows`] is `Some(0)`.
    pub fn resolved_rows(self) -> crate::Result<u32> {
        match self.rows {
            Some(0) => Err(Error::from(ProtocolError::ZeroPageSize)),
            Some(n) => Ok(n),
            None => Ok(Self::DEFAULT_ROWS),
        }
    }

    /// `Some(true)` when [`Self::terse`] is set; `None` otherwise so the
    /// wire field is omitted.
    pub(crate) fn terse_on_wire(self) -> Option<bool> {
        self.terse.then_some(true)
    }
}

/// OUT-only parameter placeholder for a stored-procedure `CALL`.
///
/// Pass one converted value at each text OUT marker when calling
/// [`crate::Job::execute_with`] or [`Query::execute_with`]. Mapepire server
/// 2.3.2 uses a non-null placeholder to register the actual OUT type from
/// the procedure's parameter metadata. For IN and INOUT markers, pass
/// the input value, including [`serde_json::Value::Null`] for SQL NULL.
///
/// # Example
///
/// ```
/// use mapepire::OutParameter;
/// use serde_json::{Value, json};
///
/// let params = [json!("hello"), OutParameter::Text.into()];
/// assert_eq!(params, [Value::from("hello"), Value::from("")]);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutParameter {
    /// OUT-only `CHAR` or `VARCHAR`. Converts to an empty JSON string.
    Text,
}

impl From<OutParameter> for serde_json::Value {
    fn from(parameter: OutParameter) -> Self {
        match parameter {
            OutParameter::Text => Self::String(String::new()),
        }
    }
}

/// Own a 2-D parameter batch for one `prepare_sql_execute`.
///
/// Rejects an empty outer list (invalid JSON batch). Does not flatten a
/// 2-D input into one set; a single inner set still flattens on the wire
/// via the serializer (`[7]`, not `[[7]]`).
pub(crate) fn owned_parameter_sets(
    sets: &[Vec<serde_json::Value>],
) -> crate::Result<Vec<Vec<serde_json::Value>>> {
    if sets.is_empty() {
        Err(Error::from(ProtocolError::EmptyParameterSets))
    } else {
        Ok(sets.to_vec())
    }
}

/// Internal state machine for [`Rows::stream`].
///
/// Kept at module level so the closure in `unfold` doesn't define a struct
/// after local `let` statements (clippy `items_after_statements`).
struct StreamState {
    rows: std::vec::IntoIter<serde_json::Map<String, serde_json::Value>>,
    cont_id: Option<String>,
    done: bool,
    handle: DispatcherHandle,
    ids: Arc<IdAllocator>,
    page_size: u32,
}

impl Drop for StreamState {
    fn drop(&mut self) {
        // If the stream was dropped mid-iteration with the cursor still
        // open, fire a best-effort sqlclose. `done` is set when the
        // server reports `is_done = true` (see `unfold` body), so we
        // skip the close in the natural-exhaustion path. `cont_id` here
        // is the opening request id.
        if !self.done
            && let Some(cont_id) = self.cont_id.take()
        {
            spawn_close(self.handle.clone(), cont_id);
        }
    }
}

/// Prepared-statement handle.
///
/// Constructed by [`crate::Job::prepare`]. Live daemons often ack
/// `prepare_sql` as `{id, success:true}` with **no** `cont_id` (the
/// request id *is* the handle per PROTOCOL.md). In that case `Query`
/// caches the SQL on the client and each [`Query::execute_with`] sends
/// `prepare_sql_execute` (mapepire-js). When the daemon does return a
/// `cont_id`, subsequent executes use the `execute` opcode with that
/// handle.
///
/// Drop sends a best-effort `sqlclose` only when a server-side handle
/// exists.
///
/// `Query` is deliberately `!Clone` — ownership is exclusive. Wrap in
/// `Arc<Mutex<Query>>` or use a separate prepared statement per task if you
/// need shared access.
///
/// # Example
///
/// ```no_run
/// # use mapepire::{DaemonServer, Job, TlsConfig};
/// # async fn example() -> mapepire::Result<()> {
/// # let server = DaemonServer::builder()
/// #     .host("ibmi.example.com")
/// #     .user("MYUSER")
/// #     .password("s3cret".to_string())
/// #     .tls(TlsConfig::Verified)
/// #     .build()
/// #     .expect("missing required field");
/// let job = Job::connect(&server).await?;
/// let query = job.prepare("SELECT * FROM ORDERS WHERE CUSTNO = ?").await?;
/// let rows = query.execute_with(&[serde_json::json!(42)]).await?;
/// drop(rows);
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Query {
    /// Server-assigned continuation id, when the daemon returned one.
    /// `None` (or empty) means execute via `prepare_sql_execute` with
    /// [`Self::sql`].
    cont_id: Option<String>,
    /// SQL text from [`crate::Job::prepare`]. Used when `cont_id` is
    /// absent so execute can send `prepare_sql_execute`.
    sql: String,
    /// Cloned dispatcher handle for issuing follow-up requests.
    handle: DispatcherHandle,
    /// Originating [`crate::Job`]'s allocator, cloned at `prepare`.
    ids: Arc<IdAllocator>,
}

impl Query {
    /// Create a new `Query` from a prepare ack, a clone of the
    /// connection's [`DispatcherHandle`], and the job's [`IdAllocator`].
    ///
    /// `cont_id` is `None` when the live daemon acked prepare without a
    /// server handle; execute then sends `prepare_sql_execute`.
    pub(crate) fn new(
        cont_id: Option<String>,
        sql: String,
        handle: DispatcherHandle,
        ids: Arc<IdAllocator>,
    ) -> Self {
        Self {
            cont_id,
            sql,
            handle,
            ids,
        }
    }

    fn server_handle(&self) -> Option<&str> {
        self.cont_id.as_deref().filter(|c| !c.is_empty())
    }

    /// Execute the prepared statement with no parameters.
    ///
    /// # Errors
    ///
    /// [`Error::Server`] for daemon-side SQL errors (with SQLSTATE);
    /// [`Error::Transport`]/[`Error::Protocol`] for connection issues.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let query = job.prepare("SELECT 1 FROM SYSIBM.SYSDUMMY1").await?;
    /// let rows = query.execute().await?;
    /// drop(rows);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute(&self) -> crate::Result<Rows> {
        self.execute_inner(None, ExecuteOptions::default()).await
    }

    /// Execute the prepared statement with no parameters and explicit
    /// [`ExecuteOptions`].
    ///
    /// # Errors
    ///
    /// As [`Query::execute`], plus [`Error::Protocol`] when
    /// [`ExecuteOptions::rows`] is `Some(0)`.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, ExecuteOptions, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let query = job.prepare("SELECT 1 FROM SYSIBM.SYSDUMMY1").await?;
    /// let rows = query
    ///     .execute_opts(ExecuteOptions {
    ///         rows: Some(50),
    ///         terse: false,
    ///     })
    ///     .await?;
    /// drop(rows);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute_opts(&self, opts: ExecuteOptions) -> crate::Result<Rows> {
        self.execute_inner(None, opts).await
    }

    /// Execute the prepared statement with a single parameter set.
    ///
    /// For a stored-procedure `CALL`, use [`OutParameter::Text`] at
    /// OUT-only text markers and read values from [`Rows::output_parms`].
    ///
    /// # Errors
    ///
    /// [`Error::Server`] for daemon-side SQL errors (with SQLSTATE);
    /// [`Error::Transport`]/[`Error::Protocol`] for connection issues.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let query = job.prepare("SELECT * FROM ORDERS WHERE CUSTNO = ?").await?;
    /// let rows = query.execute_with(&[serde_json::json!(42)]).await?;
    /// drop(rows);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute_with(&self, params: &[serde_json::Value]) -> crate::Result<Rows> {
        self.execute_inner(Some(params.to_vec()), ExecuteOptions::default())
            .await
    }

    /// Execute the prepared statement with a single parameter set and
    /// explicit [`ExecuteOptions`].
    ///
    /// # Errors
    ///
    /// As [`Query::execute_with`], plus [`Error::Protocol`] when
    /// [`ExecuteOptions::rows`] is `Some(0)`.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, ExecuteOptions, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let query = job.prepare("SELECT * FROM ORDERS WHERE CUSTNO = ?").await?;
    /// let rows = query
    ///     .execute_with_opts(
    ///         &[serde_json::json!(42)],
    ///         ExecuteOptions {
    ///             rows: Some(50),
    ///             terse: false,
    ///         },
    ///     )
    ///     .await?;
    /// drop(rows);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute_with_opts(
        &self,
        params: &[serde_json::Value],
        opts: ExecuteOptions,
    ) -> crate::Result<Rows> {
        self.execute_inner(Some(params.to_vec()), opts).await
    }

    async fn execute_inner(
        &self,
        params: Option<Vec<serde_json::Value>>,
        opts: ExecuteOptions,
    ) -> crate::Result<Rows> {
        let page_size = opts.resolved_rows()?;
        let terse = opts.terse_on_wire();
        let id = self.ids.next();
        let request = match self.server_handle() {
            Some(cont_id) => Request::Execute {
                id: id.clone(),
                cont_id: cont_id.to_owned(),
                parameters: params,
                rows: Some(page_size),
                terse,
            },
            None => Request::PrepareSqlExecute {
                id: id.clone(),
                sql: self.sql.clone(),
                parameters: params.map(|p| vec![p]),
                rows: Some(page_size),
                terse,
            },
        };
        let resp = self.handle.send(request).await?;
        match resp {
            Response::QueryResult(q) if q.id == id => {
                Ok(Rows::new(q, self.handle.clone(), page_size))
            }
            Response::Error(e) => Err(crate::job_helpers::server_error(e)),
            ref other => Err(crate::job_helpers::unexpected(other)),
        }
    }

    /// Execute the prepared statement once per parameter set in `batches`.
    /// Returns one [`Rows`] per execution.
    ///
    /// Sequential: N round-trips. For one `prepare_sql_execute` with 2-D
    /// `parameters`, use [`Query::execute_sets`].
    ///
    /// The first execution failure is returned as `Err`; results from
    /// previously-completed executions in this call are not returned
    /// (fail-fast). No transactional rollback is performed — use an explicit
    /// SQL transaction if atomicity is required.
    ///
    /// # Errors
    ///
    /// [`Error::Server`] for daemon-side SQL errors (with SQLSTATE);
    /// [`Error::Transport`]/[`Error::Protocol`] for connection issues.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let query = job.prepare("INSERT INTO T VALUES(?)").await?;
    /// let batches: &[&[serde_json::Value]] = &[&[serde_json::json!(1)], &[serde_json::json!(2)]];
    /// let results = query.execute_batch(batches).await?;
    /// assert_eq!(results.len(), 2);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute_batch(
        &self,
        batches: &[&[serde_json::Value]],
    ) -> crate::Result<Vec<Rows>> {
        let mut out = Vec::with_capacity(batches.len());
        for params in batches {
            out.push(self.execute_with(params).await?);
        }
        Ok(out)
    }

    /// Execute every parameter set in **one** `prepare_sql_execute`.
    ///
    /// JS `Query.addToBatch` / 2-D `parameters`. Two or more sets stay
    /// nested (`[[1,"a"],[2,"b"]]`). A single set still flattens on the
    /// wire (`[7]`). Does not use the `execute` opcode even when a server
    /// handle exists.
    ///
    /// An empty outer list is [`Error::Protocol`]
    /// ([`crate::ProtocolError::EmptyParameterSets`]) and is not sent.
    ///
    /// [`Query::execute_batch`] stays sequential (N round-trips, N
    /// [`Rows`]). Do not use that for a one-shot batch.
    ///
    /// # Errors
    ///
    /// As [`Query::execute_with_opts`], plus [`Error::Protocol`] when
    /// `sets` is empty.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, ExecuteOptions, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password(String::from("test") + "-only")
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let query = job.prepare("INSERT INTO T VALUES(?,?)").await?;
    /// let sets = vec![
    ///     vec![serde_json::json!(1), serde_json::json!("a")],
    ///     vec![serde_json::json!(2), serde_json::json!("b")],
    /// ];
    /// let rows = query.execute_sets(&sets, ExecuteOptions::default()).await?;
    /// drop(rows);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute_sets(
        &self,
        sets: &[Vec<serde_json::Value>],
        opts: ExecuteOptions,
    ) -> crate::Result<Rows> {
        let parameters = owned_parameter_sets(sets)?;
        let page_size = opts.resolved_rows()?;
        let terse = opts.terse_on_wire();
        let id = self.ids.next();
        let request = Request::PrepareSqlExecute {
            id: id.clone(),
            sql: self.sql.clone(),
            parameters: Some(parameters),
            rows: Some(page_size),
            terse,
        };
        let resp = self.handle.send(request).await?;
        match resp {
            Response::QueryResult(q) if q.id == id => {
                Ok(Rows::new(q, self.handle.clone(), page_size))
            }
            Response::Error(e) => Err(crate::job_helpers::server_error(e)),
            ref other => Err(crate::job_helpers::unexpected(other)),
        }
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        // Best-effort sqlclose only when the daemon gave us a handle.
        // Live prepare acks with no `cont_id` never opened a cursor.
        if let Some(cont_id) = self.cont_id.take().filter(|c| !c.is_empty()) {
            spawn_close(self.handle.clone(), cont_id);
        }
    }
}

/// Issue a fire-and-forget `sqlclose` for `cont_id` on `handle`.
///
/// Shared between `Drop for Query`, `Drop for Rows`, and the inner
/// `Drop for StreamState` so every cursor-owning destructor uses the
/// same id format and runtime guard.
///
/// If the originating `Job` has already been dropped, the dispatcher's
/// mpsc receiver is gone — `handle.send(SqlClose)` returns
/// `TransportError::Closed` and the `let _` swallows it. The server-side
/// cursor then leaks until the daemon's idle timer reaps it, matching the
/// protocol's normal idle-expiry path. Acceptable for v0.2.
///
/// See [`crate::job_helpers::spawn_best_effort`] for the runtime-guard
/// rationale.
pub(crate) fn spawn_close(handle: DispatcherHandle, cont_id: String) {
    // cont_id is server-issued and unique per cursor / prepared
    // statement, so `close-{cont_id}` is also unique among pending
    // dispatcher entries — no IdAllocator coupling needed.
    let id = format!("close-{cont_id}");
    crate::job_helpers::spawn_best_effort(async move {
        let _ = handle.send(Request::SqlClose { id, cont_id }).await;
    });
}

/// Result-set rows and paging cursor. Constructed by [`crate::Job::execute`],
/// [`crate::Job::execute_with`], and [`Query::execute_with`].
///
/// The first page of rows is available immediately in the `inner` field.
/// Additional pages are fetched lazily on demand by [`Rows::stream`] via
/// `sqlmore`.
///
/// Like [`Query`], `Rows` is `!Clone` — it owns the server-side result-set
/// state. Dropping a fully-consumed `Rows` (the server set `is_done`) does
/// not issue a close; dropping a partially-consumed one issues a
/// best-effort `sqlclose` to release the server-side cursor. Once
/// [`Rows::stream`] is called the cursor moves into the returned stream's
/// state, and the same best-effort `sqlclose` fires if the stream is
/// dropped before exhaustion.
///
/// # Example
///
/// ```no_run
/// # use mapepire::{DaemonServer, Job, Row, TlsConfig};
/// # use futures::{StreamExt, pin_mut};
/// # async fn example() -> mapepire::Result<()> {
/// # let server = DaemonServer::builder()
/// #     .host("ibmi.example.com")
/// #     .user("MYUSER")
/// #     .password("s3cret".to_string())
/// #     .tls(TlsConfig::Verified)
/// #     .build()
/// #     .expect("missing required field");
/// let job = Job::connect(&server).await?;
/// let rows = job
///     .execute("SELECT EMPNO, FIRSTNME FROM CORPDATA.EMPLOYEE")
///     .await?;
/// let stream = rows.stream();
/// pin_mut!(stream);
/// while let Some(result) = stream.next().await {
///     let row: Row = result?;
///     let empno: String = row.get("EMPNO")?;
///     let name: String = row.get("FIRSTNME")?;
///     println!("{empno}: {name}");
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Rows {
    /// The first page of rows from the initial SQL response.
    inner: QueryResult,
    /// Cloned dispatcher handle for issuing `sqlmore` / `sqlclose`.
    handle: DispatcherHandle,
    /// Page size used on the opening execute; reused for `sqlmore`.
    page_size: u32,
    /// Cursor for `sqlmore` / `sqlclose`. Opening request `id` per
    /// PROTOCOL.md; `None` when the first page is already done or after
    /// ownership moves into [`Rows::stream`].
    cursor: Option<String>,
}

impl Rows {
    /// Create a new `Rows` from the initial [`QueryResult`] and a clone of
    /// the connection's [`DispatcherHandle`].
    pub(crate) fn new(inner: QueryResult, handle: DispatcherHandle, page_size: u32) -> Self {
        let cursor = if inner.is_done {
            None
        } else {
            inner.cursor_handle().map(str::to_owned)
        };
        Self {
            inner,
            handle,
            page_size,
            cursor,
        }
    }

    /// `true` when the daemon reported the cursor is exhausted.
    ///
    /// This is the first-page flag. Additional pages may still arrive via
    /// [`Rows::stream`] when this is `false`.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let rows = job.execute("SELECT 1 FROM SYSIBM.SYSDUMMY1").await?;
    /// assert!(rows.is_done());
    /// assert_eq!(rows.first_page_len(), 1);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.inner.is_done
    }

    /// Number of rows already buffered from the opening execute.
    ///
    /// This is **not** the full result size. When [`Self::is_done`] is
    /// `false`, [`Rows::stream`] fetches further pages via `sqlmore`.
    #[must_use]
    pub fn first_page_len(&self) -> usize {
        self.inner.data.len()
    }

    /// Number of rows affected for INSERT/UPDATE/DELETE; `None` for SELECT.
    #[must_use]
    pub fn update_count(&self) -> Option<i64> {
        if self.inner.has_results || self.inner.update_count < 0 {
            None
        } else {
            Some(self.inner.update_count)
        }
    }

    /// `true` if the query produced a result set (SELECT), `false` for DML / DDL.
    #[must_use]
    pub fn has_results(&self) -> bool {
        self.inner.has_results
    }

    /// Column metadata from the daemon's response, in declared order.
    ///
    /// Returns `None` for DML / DDL / commands (where `has_results` is false —
    /// the `update_count` path). Returns `Some(&[..])` for SELECT statements.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let rows = job
    ///     .execute("SELECT EMPNO, SALARY FROM CORPDATA.EMPLOYEE")
    ///     .await?;
    /// if let Some(cols) = rows.columns() {
    ///     for col in cols {
    ///         println!("col: {} ({:?})", col.name, col.type_name);
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn columns(&self) -> Option<&[crate::protocol::Column]> {
        if self.inner.has_results {
            Some(&self.inner.metadata.columns)
        } else {
            None
        }
    }

    /// Output parameter values from a stored-procedure `CALL`.
    ///
    /// Empty when the statement is not a procedure or the daemon omitted
    /// `output_parms`. `IN` entries typically have
    /// [`ParameterResult::value`] `None`. There is no separate CALL
    /// opcode — use [`crate::Job::execute_with`].
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let rows = job
    ///     .execute_with(
    ///         "CALL SCHEMA.PROCEDURE_TEST(?, ?, ?)",
    ///         &[
    ///             serde_json::json!(6),
    ///             serde_json::json!(4),
    ///             serde_json::json!(0),
    ///         ],
    ///     )
    ///     .await?;
    /// assert_eq!(rows.parameter_count(), Some(3));
    /// let out = rows.output_parms();
    /// assert_eq!(out.len(), 3);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn output_parms(&self) -> &[ParameterResult] {
        &self.inner.output_parms
    }

    /// Number of parameter markers, when the daemon reported `parameter_count`.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let rows = job
    ///     .execute_with(
    ///         "CALL SCHEMA.PROCEDURE_TEST(?, ?, ?)",
    ///         &[
    ///             serde_json::json!(6),
    ///             serde_json::json!(4),
    ///             serde_json::json!(0),
    ///         ],
    ///     )
    ///     .await?;
    /// assert_eq!(rows.parameter_count(), Some(3));
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn parameter_count(&self) -> Option<u32> {
        self.inner.parameter_count
    }

    /// Parameter-marker metadata from `metadata.parameters`.
    ///
    /// Empty on ordinary SELECT/DML. For `CALL`, entries include `IN` /
    /// `INOUT` / `OUT` and names such as `P1`.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let rows = job
    ///     .execute_with(
    ///         "CALL SCHEMA.PROCEDURE_TEST(?, ?, ?)",
    ///         &[
    ///             serde_json::json!(6),
    ///             serde_json::json!(4),
    ///             serde_json::json!(0),
    ///         ],
    ///     )
    ///     .await?;
    /// let names: Vec<&str> = rows
    ///     .parameter_metadata()
    ///     .iter()
    ///     .map(|p| p.name.as_str())
    ///     .collect();
    /// assert_eq!(names, ["P1", "P2", "P3"]);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn parameter_metadata(&self) -> &[ParameterDetail] {
        &self.inner.metadata.parameters
    }

    /// Wall-clock execution time on the server.
    ///
    /// The server reports duration in milliseconds; this method converts
    /// to [`std::time::Duration`].
    #[must_use]
    pub fn execution_time(&self) -> std::time::Duration {
        std::time::Duration::from_secs_f64(self.inner.execution_time / 1000.0)
    }

    /// Stream rows as a [`futures::Stream`].
    ///
    /// Yields rows from the in-memory first page first. When the first page is
    /// exhausted and `is_done` is `false`, sends a `sqlmore` request for the
    /// next page (same size as the opening execute) and continues. Repeats
    /// until `is_done`.
    ///
    /// Each `Rows::stream` call creates a **fresh [`IdAllocator`]** scoped to
    /// the stream — this avoids contention with the [`crate::Job`]-level
    /// allocator. The cursor handle is the opening request `id` (PROTOCOL.md
    /// §6 / mapepire-js `correlationId = s.id`); live sql replies omit
    /// `cont_id`. The per-stream id sequence is only for `sqlmore` frames.
    /// Follow-up `sqlmore` uses the same page size as the opening execute.
    /// `sqlmore` is skipped when `is_done` is set.
    ///
    /// Dropping the stream mid-fetch cancels the in-flight `sqlmore` future.
    /// The dispatcher will silently discard the response when it arrives —
    /// no resource leak occurs. The stream's internal `Drop` then issues a
    /// best-effort `sqlclose` for the cursor (no `await`, no panic, no
    /// runtime requirement); if the originating [`crate::Job`] has already
    /// been dropped the close is dropped too and the daemon's idle timer
    /// reaps the cursor.
    ///
    /// If the server returns an empty page **without** setting `is_done`, the
    /// stream yields [`Error::Internal`] and halts — this indicates a daemon
    /// bug and we surface it loudly to prevent an infinite poll loop.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, Row, TlsConfig};
    /// # use futures::{StreamExt, pin_mut};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let rows = job.execute("SELECT EMPNO FROM CORPDATA.EMPLOYEE").await?;
    /// let stream = rows.stream();
    /// pin_mut!(stream);
    /// while let Some(result) = stream.next().await {
    ///     let row: Row = result?;
    ///     let empno: String = row.get("EMPNO")?;
    ///     println!("{empno}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn stream(mut self) -> impl futures::Stream<Item = crate::Result<Row>> {
        use futures::stream::unfold;

        // We own the cursor through `self.cursor`, but we cannot move fields
        // out of `self` because `Rows` has a `Drop` impl. Instead:
        //  * `take()` the cursor (leaves `None`) so `Drop for Rows` no-ops when `self` drops at the
        //    end of this function — ownership has transferred to `StreamState`.
        //  * `take()` the data Vec (leaves an empty Vec) so we don't clone the first page.
        //  * `clone()` the dispatcher handle (cheap — Arc<…> internally).
        let cursor = self.cursor.take();
        let data = std::mem::take(&mut self.inner.data);
        let handle = self.handle.clone();
        let ids = Arc::new(IdAllocator::new());

        unfold(
            StreamState {
                rows: data.into_iter(),
                cont_id: cursor,
                done: self.inner.is_done,
                handle,
                ids,
                page_size: self.page_size,
            },
            |mut state| async move {
                if let Some(row_data) = state.rows.next() {
                    return Some((Ok(Row::from_map(row_data)), state));
                }
                if state.done {
                    return None;
                }
                let cont_id = match &state.cont_id {
                    Some(c) if !c.is_empty() => c.clone(),
                    _ => return None,
                };
                let id = state.ids.next();
                let resp = state
                    .handle
                    .send(Request::SqlMore {
                        id: id.clone(),
                        cont_id,
                        rows: state.page_size,
                    })
                    .await;
                match resp {
                    Ok(Response::QueryResult(q)) if q.id == id => {
                        state.rows = q.data.into_iter();
                        state.done = q.is_done;
                        // Keep the opening request id. sqlmore replies echo
                        // the *new* request id, which is not the cursor.
                        if let Some(row_data) = state.rows.next() {
                            Some((Ok(Row::from_map(row_data)), state))
                        } else if state.done {
                            None
                        } else {
                            // Empty page without is_done is a daemon bug. Issue a best-effort
                            // close so the server-side cursor doesn't leak waiting for the idle
                            // timer, then surface Error::Internal and terminate the stream —
                            // set done = true so a careless caller who polls again gets None
                            // instead of repeatedly re-issuing sqlmore against the same
                            // misbehaving cursor.
                            if let Some(cid) = state.cont_id.take() {
                                spawn_close(state.handle.clone(), cid);
                            }
                            state.done = true;
                            Some((
                                Err(Error::Internal(
                                    "server returned empty page without is_done".into(),
                                )),
                                state,
                            ))
                        }
                    }
                    Ok(Response::Error(e)) => {
                        Some((Err(crate::job_helpers::server_error(e)), state))
                    }
                    // Defensive catch-all: the dispatcher routes responses by id, so a
                    // mismatched-id QueryResult or any other variant arriving here would
                    // indicate a dispatcher routing bug. Surface as Error::Protocol.
                    Ok(other) => Some((Err(crate::job_helpers::unexpected(&other)), state)),
                    Err(e) => Some((Err(e), state)),
                }
            },
        )
    }

    /// Eagerly materialize all rows into `Vec<T>` via [`crate::FromRow`].
    ///
    /// Consumes `self`, drives [`Rows::stream`] to exhaustion, and routes
    /// each row through `T::from_row(&row)`. The blanket impl
    /// `impl<T: DeserializeOwned> FromRow for T` preserves the v0.2
    /// ergonomics — any `serde::Deserialize` type "just works". For
    /// column-rename or custom-mapping cases, hand-implement
    /// [`crate::FromRow`] for your type to override the default.
    ///
    /// Stream-level errors (transport, protocol, server-side) and per-row
    /// decode errors short-circuit the collection via
    /// [`futures::TryStreamExt::try_collect`].
    ///
    /// # Note
    ///
    /// The entire result set is held in memory until the returned `Vec`
    /// is dropped. For large result sets prefer [`Rows::stream`] to
    /// process rows incrementally.
    ///
    /// # Errors
    ///
    /// [`Error::Transport`] / [`Error::Protocol`] / [`Error::Server`] for
    /// paging failures; [`Error::Decode`] for per-row decode failures
    /// (or whatever a hand-rolled [`crate::FromRow`] impl returns).
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// #[derive(serde::Deserialize)]
    /// struct Stat {
    ///     name: String,
    ///     count: i64,
    /// }
    /// let rows = job.execute("SELECT name, count FROM stats").await?;
    /// let stats: Vec<Stat> = rows.into_typed().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn into_typed<T>(self) -> crate::Result<Vec<T>>
    where
        T: crate::FromRow,
    {
        use futures::{StreamExt, TryStreamExt};
        self.stream()
            .map(|res| res.and_then(|row| T::from_row(&row)))
            .try_collect()
            .await
    }

    /// Stream typed rows. Each item is `T` materialized via [`crate::FromRow`].
    ///
    /// Convenience over `rows.stream().map(|res| res.and_then(|row| T::from_row(&row)))`.
    /// Errors from the underlying [`Rows::stream`] propagate; per-row decode
    /// failures surface as [`crate::Error::Decode`].
    ///
    /// # Note
    ///
    /// The blanket `impl<T: DeserializeOwned> FromRow for T` means
    /// `stream_typed::<MyDeserializeType>()` "just works" for any
    /// `serde::Deserialize` type. Hand-implement [`crate::FromRow`] for
    /// column-rename or custom-mapping cases.
    ///
    /// # Errors
    ///
    /// As [`Rows::stream`] for transport/protocol/paging errors, plus
    /// [`crate::Error::Decode`] from `T::from_row`.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use futures::TryStreamExt;
    /// # use mapepire::{DaemonServer, Job, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// # let job = Job::connect(&server).await?;
    /// #[derive(serde::Deserialize)]
    /// struct Order {
    ///     id: i64,
    /// }
    /// let rows = job.execute("SELECT id FROM ORDERS").await?;
    /// let orders: Vec<Order> = rows.stream_typed::<Order>().try_collect().await?;
    /// # let _ = orders;
    /// # Ok(()) }
    /// ```
    pub fn stream_typed<T>(self) -> impl futures::Stream<Item = crate::Result<T>> + Send
    where
        T: crate::FromRow + Send + 'static,
    {
        use futures::StreamExt;
        self.stream()
            .map(|res| res.and_then(|row| T::from_row(&row)))
    }

    /// Eagerly materialize all rows into `Vec<Row>`.
    ///
    /// Consumes `self` and drives [`Rows::stream`] to exhaustion via
    /// [`futures::TryStreamExt::try_collect`].
    ///
    /// # Note
    ///
    /// The entire result set is held in memory until the returned `Vec`
    /// is dropped. For large result sets prefer [`Rows::stream`] to
    /// process rows incrementally.
    ///
    /// # Errors
    ///
    /// [`Error::Transport`] / [`Error::Protocol`] / [`Error::Server`] for
    /// paging failures.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, Row, TlsConfig};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let rows = job
    ///     .execute("SELECT EMPNO, FIRSTNME FROM CORPDATA.EMPLOYEE")
    ///     .await?;
    /// let all_rows: Vec<Row> = rows.into_dynamic().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn into_dynamic(self) -> crate::Result<Vec<Row>> {
        use futures::TryStreamExt;
        self.stream().try_collect().await
    }
}

impl Drop for Rows {
    fn drop(&mut self) {
        // Best-effort sqlclose for the server-side cursor when the user
        // drops `Rows` *without* having called `stream()` /
        // `into_typed()` / `into_dynamic()` (each of which transfers
        // ownership of the cursor into a `StreamState`).
        //
        // Skip when the first page was already done (`cursor` is `None`)
        // — the server released the cursor. Skip after `stream()` which
        // `take()`s `cursor`.
        if let Some(cont_id) = self.cursor.take() {
            spawn_close(self.handle.clone(), cont_id);
        }
    }
}

/// A single result-set row returned by [`Rows::stream`].
///
/// Values are stored as a JSON object keyed by column name. Use [`Row::get`]
/// to deserialize a column value into a Rust type, or [`Row::try_get`] when
/// you want to distinguish "column absent" from "decode failure".
///
/// `Row` derives `Clone`, which deep-copies the inner column map. For
/// wide rows or large text/CLOB columns this can be expensive — prefer
/// borrowing where possible.
///
/// # Example
///
/// ```no_run
/// # use mapepire::{DaemonServer, Job, Row, TlsConfig};
/// # use futures::{StreamExt, pin_mut};
/// # async fn example() -> mapepire::Result<()> {
/// # let server = DaemonServer::builder()
/// #     .host("ibmi.example.com")
/// #     .user("MYUSER")
/// #     .password("s3cret".to_string())
/// #     .tls(TlsConfig::Verified)
/// #     .build()
/// #     .expect("missing required field");
/// let job = Job::connect(&server).await?;
/// let rows = job
///     .execute("SELECT EMPNO, SALARY FROM CORPDATA.EMPLOYEE")
///     .await?;
/// let stream = rows.stream();
/// pin_mut!(stream);
/// if let Some(result) = stream.next().await {
///     let row: Row = result?;
///     let empno: String = row.get("EMPNO")?;
///     let salary: Option<f64> = row.try_get("SALARY").and_then(|r| r.ok());
///     println!("{empno}: {salary:?}");
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Row {
    data: serde_json::Map<String, serde_json::Value>,
    sensitive: bool,
}

impl std::fmt::Debug for Row {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.sensitive {
            return f.write_str("Row([REDACTED])");
        }
        f.debug_struct("Row").field("data", &self.data).finish()
    }
}

impl Row {
    /// Get a typed value by column name.
    ///
    /// # Errors
    ///
    /// [`Error::Decode`] if the column is missing or the value can't be
    /// deserialized as `T`.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, Row, TlsConfig};
    /// # use futures::{StreamExt, pin_mut};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let rows = job.execute("SELECT 1 AS N FROM SYSIBM.SYSDUMMY1").await?;
    /// let stream = rows.stream();
    /// pin_mut!(stream);
    /// if let Some(result) = stream.next().await {
    ///     let row = result?;
    ///     let n: i64 = row.get("N")?;
    ///     assert_eq!(n, 1);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn get<T: serde::de::DeserializeOwned>(&self, column: &str) -> crate::Result<T> {
        let value = self.data.get(column).ok_or_else(|| Error::Decode {
            column: Some(column.to_owned()),
            source: DecodeError::MissingColumn(column.to_owned()),
        })?;
        T::deserialize(value).map_err(|e| Error::Decode {
            column: Some(column.to_owned()),
            source: self.decode_error(&e),
        })
    }

    /// Same as [`Row::get`] but returns `None` if the column is missing
    /// (instead of [`Error::Decode`]), and `Some(Err(...))` if the value
    /// exists but cannot be deserialized as `T`.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use mapepire::{DaemonServer, Job, Row, TlsConfig};
    /// # use futures::{StreamExt, pin_mut};
    /// # async fn example() -> mapepire::Result<()> {
    /// # let server = DaemonServer::builder()
    /// #     .host("ibmi.example.com")
    /// #     .user("MYUSER")
    /// #     .password("s3cret".to_string())
    /// #     .tls(TlsConfig::Verified)
    /// #     .build()
    /// #     .expect("missing required field");
    /// let job = Job::connect(&server).await?;
    /// let rows = job.execute("SELECT SALARY FROM CORPDATA.EMPLOYEE").await?;
    /// let stream = rows.stream();
    /// pin_mut!(stream);
    /// if let Some(result) = stream.next().await {
    ///     let row = result?;
    ///     // Returns None if "SALARY" column is absent; Some(Err) if present
    ///     // but not deserializable as f64.
    ///     let salary: Option<f64> = row.try_get("SALARY").transpose()?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn try_get<T: serde::de::DeserializeOwned>(
        &self,
        column: &str,
    ) -> Option<crate::Result<T>> {
        let value = self.data.get(column)?;
        Some(T::deserialize(value).map_err(|e| Error::Decode {
            column: Some(column.to_owned()),
            source: self.decode_error(&e),
        }))
    }

    /// Borrow the underlying column-name → JSON-value map.
    ///
    /// Used by the [`crate::FromRow`] blanket impl to build a
    /// `serde_json::Value::Object` for `serde_json::from_value`. Kept
    /// `pub(crate)` so the wire-shape (`serde_json::Map`) stays an
    /// implementation detail that we can change without a `SemVer` bump.
    pub(crate) fn map(&self) -> &serde_json::Map<String, serde_json::Value> {
        &self.data
    }

    /// Construct a `Row` from a column map.
    ///
    /// Crate-private — [`Rows::stream`] is the only producer of `Row`
    /// values from the wire, and `from_row.rs` unit tests use this to
    /// build rows without going through the wire pipeline.
    pub(crate) fn from_map(data: serde_json::Map<String, serde_json::Value>) -> Self {
        Self {
            data,
            sensitive: false,
        }
    }

    pub(crate) fn from_lock_map(data: serde_json::Map<String, serde_json::Value>) -> Self {
        Self {
            data,
            sensitive: true,
        }
    }

    pub(crate) fn decode_error(&self, error: &serde_json::Error) -> DecodeError {
        if self.sensitive {
            DecodeError::Serde("lock row conversion failed".into())
        } else {
            DecodeError::Serde(error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::error::ProtocolError;

    #[test]
    fn test_execute_options_default_rows_is_100() {
        assert_eq!(
            ExecuteOptions::default()
                .resolved_rows()
                .expect("default is non-zero"),
            100
        );
        assert_eq!(
            ExecuteOptions {
                rows: Some(50),
                terse: false
            }
            .resolved_rows()
            .expect("50 is non-zero"),
            50
        );
    }

    #[test]
    fn test_execute_options_rows_zero_is_err() {
        let err = ExecuteOptions {
            rows: Some(0),
            terse: false,
        }
        .resolved_rows()
        .expect_err("zero page size");
        assert!(matches!(err, Error::Protocol(ProtocolError::ZeroPageSize)));
    }

    #[test]
    fn test_execute_options_terse_on_wire_omits_false() {
        assert_eq!(ExecuteOptions::default().terse_on_wire(), None);
        assert_eq!(
            ExecuteOptions {
                rows: None,
                terse: true
            }
            .terse_on_wire(),
            Some(true)
        );
    }

    #[test]
    fn test_owned_parameter_sets_rejects_empty_outer() {
        let err = owned_parameter_sets(&[]).expect_err("empty outer");
        assert!(matches!(
            err,
            Error::Protocol(ProtocolError::EmptyParameterSets)
        ));
    }

    #[test]
    fn test_owned_parameter_sets_keeps_two_sets() {
        let sets = vec![
            vec![serde_json::json!(1), serde_json::json!("a")],
            vec![serde_json::json!(2), serde_json::json!("b")],
        ];
        let owned = owned_parameter_sets(&sets).expect("non-empty");
        assert_eq!(owned.len(), 2);
        assert_eq!(owned[0], vec![serde_json::json!(1), serde_json::json!("a")]);
    }
}
