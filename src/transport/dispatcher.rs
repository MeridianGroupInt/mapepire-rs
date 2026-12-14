//! Per-`Job` dispatcher task.
//!
//! Owns the WebSocket transport for one connection. Callers enqueue
//! requests via `DispatcherHandle::send`, which returns a
//! `oneshot::Receiver<Response>` for the matching reply. The dispatcher
//! runs an event loop that:
//!
//! 1. Pulls the next outgoing request from the send-queue mpsc.
//! 2. Records `pending[id] = oneshot::Sender`.
//! 3. Writes the request to the socket.
//! 4. Reads the next inbound frame.
//! 5. Parses it as `Response`, looks up the id in `pending`, and routes the response through the
//!    matching oneshot.
//! 6. On socket close or local shutdown, drains every pending entry with `Error::Transport(Closed)`
//!    so no caller hangs.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::error::{Error, ProtocolError, TransportError};
use crate::protocol::{Request, Response};

/// Kind of outstanding request, used to remap live untagged acks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingKind {
    Connect,
    Ping,
    GetDbJob,
    GetVersion,
    PrepareSql,
    SetConfig,
    SqlClose,
    Exit,
    GetTraceData,
    Other,
}

/// One pending correlation slot.
struct Pending {
    reply: oneshot::Sender<Result<Response, Error>>,
    frame: Option<oneshot::Sender<Bytes>>,
    kind: PendingKind,
}
use crate::transport::BoxedTransport;

/// Bounded outbound queue capacity. 64 slots is enough to absorb burst
/// concurrency without unbounded memory growth on a runaway sender.
/// Revisit if real workloads expose contention.
const SEND_QUEUE_CAPACITY: usize = 64;

/// Outbound message: the serialized request bytes + a slot to deliver
/// the response into.
struct Outbound {
    /// Caller-supplied correlation id used to route the response back.
    id: String,
    /// Pre-serialized request bytes ready to write to the socket.
    bytes: Bytes,
    /// One-shot channel the dispatcher uses to deliver the response (or
    /// a transport/protocol error) back to the caller.
    reply: oneshot::Sender<Result<Response, Error>>,
    frame: Option<oneshot::Sender<Bytes>>,
    /// Outstanding request kind, for live untagged ack remapping.
    kind: PendingKind,
}

/// Caller-facing handle for issuing requests through the dispatcher.
#[derive(Clone, Debug)]
pub(crate) struct DispatcherHandle {
    tx: mpsc::Sender<Outbound>,
    task: tokio::task::AbortHandle,
    pub(crate) runtime: tokio::runtime::Handle,
}

impl DispatcherHandle {
    /// A dedicated owner must notice idle connection loss even without pending SQL.
    pub(crate) async fn closed(&self) {
        self.tx.closed().await;
    }

    /// Closed jobs must go through pool recycling before further dispatch.
    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Fail closed if the daemon cannot confirm resource disposal.
    pub(crate) async fn retire(&self) {
        self.task.abort();
        self.closed().await;
    }

    /// Send a `Request`. Returns a future that resolves once the matching
    /// `Response` arrives. Dropping the future is cancellation-safe: the
    /// pending entry is removed when the receiver drops; any response
    /// that arrives after is silently discarded.
    pub(crate) async fn send(&self, request: Request) -> crate::Result<Response> {
        self.enqueue(request, None)
            .await?
            .await
            .map_err(|_| Error::from(TransportError::Closed))?
    }

    /// Also return the correlated original frame for exact numeric checks.
    /// Ordinary requests never retain frames or allocate a second channel.
    pub(crate) async fn send_with_frame(
        &self,
        request: Request,
    ) -> crate::Result<(Response, Bytes)> {
        let (tx, rx) = oneshot::channel();
        let response = self
            .enqueue(request, Some(tx))
            .await?
            .await
            .map_err(|_| Error::from(TransportError::Closed))??;
        let bytes = rx.await.map_err(|_| Error::from(TransportError::Closed))?;
        Ok((response, bytes))
    }

    /// Split queue admission from waiting so a cancelled SQL operation
    /// can transfer the pending reply to its cleanup task.
    pub(crate) async fn enqueue(
        &self,
        request: Request,
        frame: Option<oneshot::Sender<Bytes>>,
    ) -> crate::Result<oneshot::Receiver<crate::Result<Response>>> {
        let id = request_id(&request).to_string();
        let kind = pending_kind(&request);
        let bytes = serde_json::to_vec(&request)
            .map(Bytes::from)
            .map_err(|e| Error::from(ProtocolError::Json(e)))?;
        let (reply_tx, reply_rx) = oneshot::channel();

        self.tx
            .send(Outbound {
                id,
                bytes,
                reply: reply_tx,
                frame,
                kind,
            })
            .await
            .map_err(|_| Error::from(TransportError::Closed))?;

        Ok(reply_rx)
    }
}

/// Dispatcher task handle (for joining on shutdown). `Job` keeps it for
/// the lifetime of the connection; dropping it aborts the dispatcher.
pub(crate) struct Dispatcher {
    handle: DispatcherHandle,
    join: JoinHandle<()>,
}

impl Dispatcher {
    /// Returns a fresh `DispatcherHandle` cloned from the internal one.
    /// Cheap — `mpsc::Sender` is `Arc`-backed.
    pub(crate) fn handle(&self) -> DispatcherHandle {
        self.handle.clone()
    }

    /// Spawn the dispatcher task on the current Tokio runtime.
    ///
    /// `in_flight` is shared with the owning [`crate::job::JobInner`] via
    /// [`Arc`] so the v0.3 pool router can read the count for least-loaded
    /// selection while the dispatcher task mutates it. The dispatcher
    /// increments after a successful socket write, decrements when the
    /// matching response is routed, and decrements once per drained
    /// pending entry on socket-close paths.
    pub(crate) fn spawn(transport: BoxedTransport, in_flight: Arc<AtomicU32>) -> Self {
        // Bounded queue; back-pressure protects against runaway senders.
        let (tx, rx) = mpsc::channel::<Outbound>(SEND_QUEUE_CAPACITY);
        let join = tokio::spawn(run(transport, rx, in_flight));
        let handle = DispatcherHandle {
            tx,
            task: join.abort_handle(),
            runtime: tokio::runtime::Handle::current(),
        };
        Self { handle, join }
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        // Aborts the spawned task; pending entries inside the loop drop
        // their oneshot::Sender, which causes any awaiting caller to
        // receive Err(TransportError::Closed) via send().
        self.join.abort();
    }
}

fn protocol_decode_error(err: serde_json::Error) -> ProtocolError {
    let msg = err.to_string();
    if msg.contains("terse row data requires metadata.columns") {
        ProtocolError::TerseRowsWithoutColumns
    } else {
        ProtocolError::Json(err)
    }
}

/// Pull the `id` field from any `Request` variant. Centralized here so
/// the dispatcher doesn't need to match every variant.
//
// `clippy::match_same_arms` would have us collapse every arm into a
// single OR-pattern. Keep them separate: one arm per variant is a
// compile-time guard against forgetting to extend `request_id` when a
// new `Request` variant lands, and several variants will likely grow
// per-variant id resolution (e.g., a future variant pulling id from a
// nested struct field) which a merged arm would have to be re-split
// for anyway.
#[allow(clippy::match_same_arms)]
fn request_id(request: &Request) -> &str {
    match request {
        Request::Connect { id, .. } => id,
        Request::Sql { id, .. } => id,
        Request::PrepareSql { id, .. } => id,
        Request::PrepareSqlExecute { id, .. } => id,
        Request::Execute { id, .. } => id,
        Request::SqlMore { id, .. } => id,
        Request::SqlClose { id, .. } => id,
        Request::Cl { id, .. } => id,
        Request::GetVersion { id } => id,
        Request::GetDbJob { id } => id,
        Request::SetConfig { id, .. } => id,
        Request::GetTraceData { id } => id,
        Request::Dove { id, .. } => id,
        Request::Ping { id } => id,
        Request::Exit { id } => id,
    }
}

#[allow(clippy::match_same_arms)]
fn pending_kind(request: &Request) -> PendingKind {
    match request {
        Request::Connect { .. } => PendingKind::Connect,
        Request::Ping { .. } => PendingKind::Ping,
        Request::GetDbJob { .. } => PendingKind::GetDbJob,
        Request::GetVersion { .. } => PendingKind::GetVersion,
        Request::PrepareSql { .. } => PendingKind::PrepareSql,
        Request::SetConfig { .. } => PendingKind::SetConfig,
        Request::SqlClose { .. } => PendingKind::SqlClose,
        Request::Exit { .. } => PendingKind::Exit,
        Request::GetTraceData { .. } => PendingKind::GetTraceData,
        Request::Sql { .. }
        | Request::PrepareSqlExecute { .. }
        | Request::Execute { .. }
        | Request::SqlMore { .. }
        | Request::Cl { .. }
        | Request::Dove { .. } => PendingKind::Other,
    }
}

/// Live untagged `{id, success, job}` is `Connected`. After handshake the
/// same shape is `getdbjob`. Untagged `{id, success}` is `Pong`; remap
/// when the outstanding request is sqlclose/setconfig/exit/`prepare_sql`/
/// `gettracedata`. Ping stays `Pong`. When `tracedata` is on the wire,
/// decode already produced [`Response::TraceData`] — do not remap that
/// into an empty buffer.
fn remap_response(kind: PendingKind, response: Response) -> Response {
    match (kind, response) {
        (PendingKind::GetDbJob, Response::Connected { id, job, .. }) => Response::DbJob {
            id,
            success: true,
            job,
        },
        (PendingKind::SetConfig, Response::Pong { id }) => {
            Response::ConfigSet { id, success: true }
        }
        (PendingKind::SqlClose, Response::Pong { id }) => Response::SqlClosed { id, success: true },
        (PendingKind::Exit, Response::Pong { id }) => Response::Exited { id },
        // Live `prepare_sql` success is `{id, success:true}` with no `cont_id`
        // (PROTOCOL.md: the request id *is* the handle). Decode lands on
        // Pong; remap to a prepared ack with an empty handle so `Job::prepare`
        // can keep a client-side SQL cache and send `prepare_sql_execute`.
        (PendingKind::PrepareSql, Response::Pong { id }) => Response::PreparedStatement {
            id,
            success: true,
            cont_id: String::new(),
            execution_time: 0.0,
        },
        // Live gettracedata may omit `tracedata` on an empty IN_MEM buffer.
        // Decode then yields Pong; remap so `Job::fetch_trace` is not
        // `unexpected`. A present `tracedata` key is already TraceData.
        (PendingKind::GetTraceData, Response::Pong { id }) => Response::TraceData {
            id,
            success: true,
            tracedata: String::new(),
        },
        (_, other) => other,
    }
}

/// Pull the `id` from a `Response` for routing back to the matching
/// `pending` entry. Every `Response` variant in the v0.1-pinned wire
/// protocol carries an id, so this is infallible — confirmed against
/// `src/protocol/response.rs` (each `Response::Foo { id, .. }` and
/// `QueryResult::id` / `ErrorResponse::id`). The plan text returned an
/// `Option` defensively; clippy's `unnecessary_wraps` flagged it, and
/// the v0.1 protocol shape supports tightening to `&str`.
//
// `clippy::match_same_arms`: same rationale as `request_id` — keep one
// arm per variant as a compile-time exhaustiveness reminder.
#[allow(clippy::match_same_arms)]
fn response_id(response: &Response) -> &str {
    match response {
        Response::Connected { id, .. } => id,
        Response::Pong { id } => id,
        Response::Exited { id } => id,
        Response::QueryResult(q) => &q.id,
        Response::PreparedStatement { id, .. } => id,
        Response::SqlClosed { id, .. } => id,
        Response::ClResult { id, .. } => id,
        Response::Version { id, .. } => id,
        Response::DbJob { id, .. } => id,
        Response::ConfigSet { id, .. } => id,
        Response::TraceData { id, .. } => id,
        Response::DoveResult { id, .. } => id,
        Response::Error(e) => &e.id,
    }
}

/// Aborting the dispatcher drops every pending reply sender without going
/// through the normal transport drain. No request survives task exit.
struct ClearInFlight<'a>(&'a AtomicU32);

impl Drop for ClearInFlight<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

async fn run(
    mut transport: BoxedTransport,
    mut rx: mpsc::Receiver<Outbound>,
    in_flight: Arc<AtomicU32>,
) {
    let _clear = ClearInFlight(&in_flight);
    let mut pending: HashMap<String, Pending> = HashMap::new();

    loop {
        tokio::select! {
            // New outgoing request from a caller.
            outbound = rx.recv() => {
                match outbound {
                    Some(Outbound { id, bytes, reply, frame, kind }) => {
                        // Body of the resolved arm — runs to completion outside select!'s
                        // polling set; not subject to mid-flush cancellation.
                        if let Err(e) = transport.send(bytes).await {
                            let _ = reply.send(Err(Error::from(e)));
                            // Socket dead — drain everything pending and exit. The failed
                            // request was never inserted into `pending` and never bumped
                            // `in_flight`, so no decrement is owed for it here; `drain_pending`
                            // covers everything that *was* inserted.
                            drain_pending(&mut pending, &in_flight, TransportError::Closed);
                            return;
                        }
                        // Send succeeded — track the request as in-flight and stash
                        // the reply slot for the matching response. Order matters:
                        // increment first so the counter is observable to the pool
                        // router before any other branch of `select!` can fire.
                        in_flight.fetch_add(1, Ordering::Relaxed);
                        // Entries for cancelled futures (caller dropped reply_rx) remain
                        // here until the matching response arrives and is silently discarded
                        // or shutdown drains. If a duplicate correlation id ever arrives,
                        // keep `in_flight` aligned with `pending.len()` and fail the
                        // displaced waiter explicitly.
                        if let Some(displaced) = pending.insert(id, Pending { reply, frame, kind }) {
                            in_flight.fetch_sub(1, Ordering::Relaxed);
                            let _ = displaced.reply.send(Err(Error::Internal(
                                "duplicate in-flight request correlation id".into(),
                            )));
                        }
                    }
                    None => {
                        // All handles dropped; exit cleanly.
                        return;
                    }
                }
            }

            // Inbound frame from the daemon.
            frame = transport.next() => {
                match frame {
                    Some(Ok(bytes)) => {
                        let value: serde_json::Value = match serde_json::from_slice(&bytes) {
                            Ok(v) => v,
                            Err(e) => {
                                // Truncated / non-JSON stream — fatal.
                                drain_pending_with_error(
                                    &mut pending,
                                    &in_flight,
                                    Error::from(ProtocolError::Json(e)),
                                );
                                return;
                            }
                        };
                        match serde_json::from_value::<Response>(value.clone()) {
                            Ok(response) => {
                                let id = response_id(&response).to_owned();
                                if let Some(slot) = pending.remove(&id) {
                                    in_flight.fetch_sub(1, Ordering::Relaxed);
                                    // Only an untagged live success can stand in for a prepare or close ack.
                                    // A tagged pong carries no success flag after decoding.
                                    let response = if matches!(slot.kind, PendingKind::SqlClose | PendingKind::PrepareSql)
                                        && value.get("type").is_some()
                                    {
                                        response
                                    } else {
                                        remap_response(slot.kind, response)
                                    };
                                    if let Some(frame) = slot.frame {
                                        let _ = frame.send(bytes);
                                    }
                                    let _ = slot.reply.send(Ok(response));
                                }
                            }
                            Err(e) => {
                                // One unrecognized object fails that request; keep reading.
                                if let Some(id) = value.get("id").and_then(serde_json::Value::as_str)
                                    && let Some(slot) = pending.remove(id)
                                {
                                    in_flight.fetch_sub(1, Ordering::Relaxed);
                                    let _ = slot.reply.send(Err(Error::from(protocol_decode_error(e))));
                                }
                            }
                        }
                    }
                    Some(Err(e)) => {
                        drain_pending_with_error(&mut pending, &in_flight, Error::from(e));
                        return;
                    }
                    None => {
                        // Peer closed cleanly.
                        drain_pending(&mut pending, &in_flight, TransportError::Closed);
                        return;
                    }
                }
            }
        }
    }
}

fn drain_pending(
    pending: &mut HashMap<String, Pending>,
    in_flight: &Arc<AtomicU32>,
    closed: TransportError,
) {
    let mut iter = pending.drain();
    if let Some((_id, slot)) = iter.next() {
        in_flight.fetch_sub(1, Ordering::Relaxed);
        let _ = slot.reply.send(Err(Error::from(closed)));
    }
    for (_id, slot) in iter {
        in_flight.fetch_sub(1, Ordering::Relaxed);
        let _ = slot.reply.send(Err(Error::from(TransportError::Closed)));
    }
}

fn drain_pending_with_error(
    pending: &mut HashMap<String, Pending>,
    in_flight: &Arc<AtomicU32>,
    err: Error,
) {
    let mut iter = pending.drain();
    if let Some((_id, slot)) = iter.next() {
        in_flight.fetch_sub(1, Ordering::Relaxed);
        let _ = slot.reply.send(Err(err));
    }
    for (_id, slot) in iter {
        in_flight.fetch_sub(1, Ordering::Relaxed);
        let _ = slot.reply.send(Err(Error::from(TransportError::Closed)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ClMessage, ErrorResponse, QueryMetaData, QueryResult};

    /// Build a fresh `Request` of every variant and check `request_id`
    /// returns the carried `id`. If a new variant is added without
    /// updating `request_id`, the match will fail to compile and this
    /// test won't even build — which is the intended canary.
    #[test]
    fn test_request_id_returns_carried_id_for_every_variant() {
        let id = "test-id".to_string();
        let cases: &[Request] = &[
            Request::Connect {
                id: id.clone(),
                technique: "tcp".into(),
                application: "mapepire-rs".into(),
                props: None,
            },
            Request::Sql {
                id: id.clone(),
                sql: "SELECT 1".into(),
                rows: None,
                parameters: None,
                terse: None,
            },
            Request::PrepareSql {
                id: id.clone(),
                sql: "SELECT 1".into(),
                terse: None,
            },
            Request::PrepareSqlExecute {
                id: id.clone(),
                sql: "SELECT 1".into(),
                parameters: None,
                rows: None,
                terse: None,
            },
            Request::Execute {
                id: id.clone(),
                cont_id: "c".into(),
                parameters: None,
                rows: None,
                terse: None,
            },
            Request::SqlMore {
                id: id.clone(),
                cont_id: "c".into(),
                rows: 10,
            },
            Request::SqlClose {
                id: id.clone(),
                cont_id: "c".into(),
            },
            Request::Cl {
                id: id.clone(),
                cmd: "DSPLIB".into(),
                terse: None,
            },
            Request::GetVersion { id: id.clone() },
            Request::GetDbJob { id: id.clone() },
            Request::SetConfig {
                id: id.clone(),
                tracedest: "FILE".into(),
                tracelevel: "ERRORS".into(),
            },
            Request::GetTraceData { id: id.clone() },
            Request::Dove {
                id: id.clone(),
                sql: "SELECT 1".into(),
                run: Some(true),
                rows: None,
                terse: None,
            },
            Request::Ping { id: id.clone() },
            Request::Exit { id: id.clone() },
        ];
        for req in cases {
            assert_eq!(request_id(req), id.as_str());
        }
    }

    /// Build a fresh `Response` of every variant and check `response_id`
    /// returns the carried `id`. Same compile-time canary intent.
    #[test]
    fn test_response_id_returns_carried_id_for_every_variant() {
        let id = "test-id".to_string();
        let qr = QueryResult {
            id: id.clone(),
            success: true,
            has_results: false,
            update_count: -1,
            cont_id: None,
            is_done: true,
            metadata: QueryMetaData {
                column_count: 0,
                columns: vec![],
                job: None,
                parameters: vec![],
            },
            data: vec![],
            execution_time: 0.0,
            error: None,
            sqlcode: None,
            sqlstate: None,
            parameter_count: None,
            output_parms: vec![],
        };
        let err = ErrorResponse {
            id: id.clone(),
            success: false,
            sqlstate: None,
            sqlcode: None,
            error: None,
            job: None,
        };
        let cases: &[Response] = &[
            Response::Connected {
                id: id.clone(),
                version: "1".into(),
                job: "J".into(),
            },
            Response::Pong { id: id.clone() },
            Response::Exited { id: id.clone() },
            Response::QueryResult(qr),
            Response::PreparedStatement {
                id: id.clone(),
                success: true,
                cont_id: "c".into(),
                execution_time: 0.0,
            },
            Response::SqlClosed {
                id: id.clone(),
                success: true,
            },
            Response::ClResult {
                id: id.clone(),
                success: true,
                messages: vec![ClMessage {
                    id: None,
                    kind: None,
                    text: None,
                }],
            },
            Response::Version {
                id: id.clone(),
                success: true,
                version: "1".into(),
            },
            Response::DbJob {
                id: id.clone(),
                success: true,
                job: "J".into(),
            },
            Response::ConfigSet {
                id: id.clone(),
                success: true,
            },
            Response::TraceData {
                id: id.clone(),
                success: true,
                tracedata: String::new(),
            },
            Response::DoveResult {
                id: id.clone(),
                success: true,
                vedata: serde_json::json!({}),
                vemetadata: None,
            },
            Response::Error(err),
        ];
        for resp in cases {
            assert_eq!(response_id(resp), id.as_str());
        }
    }

    #[test]
    fn test_remap_getdbjob_connected_to_dbjob() {
        let remapped = remap_response(
            PendingKind::GetDbJob,
            Response::Connected {
                id: "g".into(),
                version: String::new(),
                job: "123456/QUSER/QZDASOINIT".into(),
            },
        );
        assert!(matches!(
            remapped,
            Response::DbJob { id, success, job }
                if id == "g" && success && job == "123456/QUSER/QZDASOINIT"
        ));
    }

    #[test]
    fn test_remap_connect_stays_connected() {
        let remapped = remap_response(
            PendingKind::Connect,
            Response::Connected {
                id: "c".into(),
                version: String::new(),
                job: "J".into(),
            },
        );
        assert!(matches!(remapped, Response::Connected { id, .. } if id == "c"));
    }

    #[test]
    fn test_remap_pong_acks() {
        let pong = Response::Pong { id: "x".into() };
        assert!(matches!(
            remap_response(PendingKind::SetConfig, pong.clone()),
            Response::ConfigSet { id, success } if id == "x" && success
        ));
        assert!(matches!(
            remap_response(PendingKind::SqlClose, pong.clone()),
            Response::SqlClosed { id, success } if id == "x" && success
        ));
        assert!(matches!(
            remap_response(PendingKind::Exit, pong.clone()),
            Response::Exited { id } if id == "x"
        ));
        assert!(matches!(
            remap_response(PendingKind::Ping, pong.clone()),
            Response::Pong { id } if id == "x"
        ));
        assert!(matches!(
            remap_response(PendingKind::PrepareSql, pong.clone()),
            Response::PreparedStatement { id, success, cont_id, .. }
                if id == "x" && success && cont_id.is_empty()
        ));
        assert!(matches!(
            remap_response(PendingKind::GetTraceData, pong.clone()),
            Response::TraceData { id, success, tracedata }
                if id == "x" && success && tracedata.is_empty()
        ));
        let hello = Response::TraceData {
            id: "x".into(),
            success: true,
            tracedata: "hello".into(),
        };
        assert!(matches!(
            remap_response(PendingKind::GetTraceData, hello),
            Response::TraceData { tracedata, .. } if tracedata == "hello"
        ));
    }

    #[test]
    fn test_pending_kind_for_every_variant() {
        let id = "k".to_string();
        assert_eq!(
            pending_kind(&Request::Ping { id: id.clone() }),
            PendingKind::Ping
        );
        assert_eq!(
            pending_kind(&Request::GetDbJob { id: id.clone() }),
            PendingKind::GetDbJob
        );
        assert_eq!(
            pending_kind(&Request::Connect {
                id: id.clone(),
                technique: "tcp".into(),
                application: "mapepire-rs".into(),
                props: None,
            }),
            PendingKind::Connect
        );
        assert_eq!(
            pending_kind(&Request::GetTraceData { id: id.clone() }),
            PendingKind::GetTraceData
        );
        assert_eq!(
            pending_kind(&Request::Sql {
                id,
                sql: "SELECT 1".into(),
                rows: None,
                parameters: None,
                terse: None,
            }),
            PendingKind::Other
        );
    }

    struct ChannelTransport {
        out_tx: mpsc::UnboundedSender<Bytes>,
        in_rx: mpsc::UnboundedReceiver<Result<Bytes, TransportError>>,
    }

    impl futures::Sink<Bytes> for ChannelTransport {
        type Error = TransportError;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(self: std::pin::Pin<&mut Self>, item: Bytes) -> Result<(), Self::Error> {
            self.out_tx.send(item).map_err(|_| TransportError::Closed)
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl futures::Stream for ChannelTransport {
        type Item = Result<Bytes, TransportError>;

        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.in_rx.poll_recv(cx)
        }
    }

    #[test]
    fn test_rows_preserves_unwind_safety() {
        fn assert_unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        assert_unwind_safe::<crate::Rows>();
    }

    // Exercise the real dispatcher and cursor owner without network timing.
    // Paused time makes a missing close or an ignored timeout deterministic.
    struct StatementPeer {
        dispatcher: Dispatcher,
        in_flight: Arc<AtomicU32>,
        sent: mpsc::UnboundedReceiver<Bytes>,
        replies: mpsc::UnboundedSender<Result<Bytes, TransportError>>,
    }

    impl StatementPeer {
        fn new() -> Self {
            let (out_tx, sent) = mpsc::unbounded_channel();
            let (replies, in_rx) = mpsc::unbounded_channel();
            let in_flight = Arc::new(AtomicU32::new(0));
            let dispatcher = Dispatcher::spawn(
                Box::pin(ChannelTransport { out_tx, in_rx }),
                Arc::clone(&in_flight),
            );
            Self {
                dispatcher,
                in_flight,
                sent,
                replies,
            }
        }

        async fn open() -> (Self, JoinHandle<crate::Result<crate::Rows>>) {
            let mut peer = Self::new();
            let request = Request::PrepareSqlExecute {
                id: "opening".into(),
                sql: "VALUES (?)".into(),
                parameters: Some(vec![vec![serde_json::json!(1)]]),
                rows: Some(1),
                terse: None,
            };
            let execute = tokio::spawn(crate::Rows::execute(peer.dispatcher.handle(), request, 1));
            assert_eq!(peer.read("prepare_sql_execute").await["id"], "opening");
            (peer, execute)
        }

        async fn read(&mut self, kind: &str) -> serde_json::Value {
            let bytes = tokio::time::timeout(std::time::Duration::from_secs(1), self.sent.recv())
                .await
                .expect("missing request")
                .expect("dispatcher closed");
            let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(request["type"], kind);
            if matches!(kind, "sqlmore" | "sqlclose") {
                assert_eq!(request["cont_id"], "opening");
                assert_ne!(request["id"], "opening");
            }
            request
        }

        fn reply(&self, value: &serde_json::Value) {
            self.replies
                .send(Ok(Bytes::from(value.to_string())))
                .unwrap();
        }

        async fn verify_reuse(&mut self) {
            let handle = self.dispatcher.handle();
            let ping =
                tokio::spawn(async move { handle.send(Request::Ping { id: "next".into() }).await });
            self.read("ping").await;
            self.reply(&serde_json::json!({"id":"next","success":true}));
            assert!(matches!(ping.await.unwrap(), Ok(Response::Pong { .. })));
            assert!(self.sent.try_recv().is_err(), "extra request after cleanup");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_statement_reusable_handle_closes_only_on_query_drop() {
        use serde_json::json;

        let mut peer = StatementPeer::new();
        let prepare = tokio::spawn(crate::Query::prepare(
            peer.dispatcher.handle(),
            Arc::default(),
            "VALUES 1".into(),
        ));
        let request = peer.read("prepare_sql").await;
        peer.reply(&json!({"id":request["id"],"success":true,"cont_id":"opening"}));
        let query = Arc::new(prepare.await.unwrap().unwrap());

        for _ in 0..2 {
            let reusable = Arc::clone(&query);
            let execute = tokio::spawn(async move { reusable.execute().await });
            let request = peer.read("execute").await;
            assert_eq!(request["cont_id"], "opening");
            peer.reply(&json!({"id":request["id"],"success":true,"data":[{"n":1}],"is_done":true}));
            drop(execute.await.unwrap().unwrap());
            peer.verify_reuse().await;
        }

        drop(query);
        let close = peer.read("sqlclose").await;
        peer.reply(&json!({"id":close["id"],"success":true}));
        peer.verify_reuse().await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_statement_prepare_rejects_tagged_pong_and_preserves_sql_failure() {
        use serde_json::json;
        for tagged in [true, false] {
            let mut peer = StatementPeer::new();
            let prepare = tokio::spawn(crate::Query::prepare(
                peer.dispatcher.handle(),
                Arc::default(),
                "VALUES 1".into(),
            ));
            let opening = peer.read("prepare_sql").await;
            let failure = if tagged {
                json!({"id":opening["id"],"success":false,"type":"pong"})
            } else {
                json!({"id":opening["id"],"success":false,"sql_state":"42000","data":[]})
            };
            peer.reply(&failure);
            let frame = peer.sent.recv().await.unwrap();
            let close: serde_json::Value = serde_json::from_slice(&frame).unwrap();
            assert_eq!(close["type"], "sqlclose");
            assert_eq!(close["cont_id"], opening["id"]);
            peer.reply(&json!({"id":close["id"],"success":true}));
            let err = prepare.await.unwrap().unwrap_err();
            if tagged {
                assert!(matches!(err, Error::Protocol(_)));
            } else {
                assert!(matches!(err,Error::Server(e) if e.sqlstate.as_deref()==Some("42000")));
            }
            peer.verify_reuse().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_statement_failed_fetch_closes_and_terminates_stream() {
        use serde_json::json;
        let (mut peer, execute) = StatementPeer::open().await;
        peer.reply(&json!({"id":"opening","success":true,"is_done":false,"data":[{"n":1}]}));
        let stream = execute.await.unwrap().unwrap().stream();
        let collect = tokio::spawn(stream.collect::<Vec<_>>());
        let more = peer.read("sqlmore").await;
        peer.reply(&json!({"id":more["id"],"success":false,"sql_state":"22012","data":[]}));
        let close = peer.read("sqlclose").await;
        peer.reply(&json!({"id":close["id"],"success":true}));
        let rows = collect.await.unwrap();
        assert!(
            matches!(rows.as_slice(), [Ok(_),Err(Error::Server(e))] if e.sqlstate.as_deref()==Some("22012"))
        );
        peer.verify_reuse().await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_statement_final_page_waits_for_its_close_ack() {
        use serde_json::json;
        let (mut peer, execute) = StatementPeer::open().await;
        peer.reply(&json!({"id":"opening","success":true,"is_done":false,"data":[{"n":1}]}));
        let collect = tokio::spawn(execute.await.unwrap().unwrap().into_dynamic());
        let more = peer.read("sqlmore").await;
        peer.reply(&json!({"id":more["id"], "success":true, "is_done":true, "data":[{"n":2}]}));
        let close = peer.read("sqlclose").await;
        assert!(!collect.is_finished(), "must wait for positive close ack");
        peer.reply(&json!({"id":close["id"],"success":true}));
        let rows = collect.await.unwrap().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].get::<i32>("n").unwrap(), 2);
        peer.verify_reuse().await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_statement_refused_close_preserves_sql_error_and_retires_job() {
        use serde_json::json;
        let (mut peer, execute) = StatementPeer::open().await;
        peer.reply(&json!({"id":"opening","success":false,"sql_state":"22012","sql_rc":-802}));
        let close = peer.read("sqlclose").await;
        assert!(!execute.is_finished());
        peer.reply(&json!({"id":close["id"],"success":false}));
        let Err(Error::Server(error)) = execute.await.unwrap() else {
            panic!("SQL error lost")
        };
        assert_eq!(error.sqlstate.as_deref(), Some("22012"));
        assert_eq!(error.sqlcode, Some(-802));
        assert!(peer.dispatcher.handle().tx.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn test_statement_unconfirmed_close_never_returns_success_or_replays() {
        use serde_json::json;
        for reply in [
            json!({"id":"wrong","success":true}),
            json!({"id":"close-opening"}),
            json!({"type":"sql_closed","id":"close-opening","success":"true"}),
            json!({"type":"pong","id":"close-opening"}),
            json!({"id":"close-opening","success":false}),
        ] {
            let (mut peer, execute) = StatementPeer::open().await;
            peer.reply(
                &json!({"id":"opening","success":true,"has_results":false,"update_count":1}),
            );
            peer.read("sqlclose").await;
            peer.reply(&reply);
            assert!(matches!(execute.await.unwrap(), Err(Error::Transport(_))));
            assert!(peer.dispatcher.handle().tx.is_closed());
            assert!(peer.sent.try_recv().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_statement_close_timeout_fails_other_waiters_and_resets_in_flight() {
        use serde_json::json;
        let (mut peer, execute) = StatementPeer::open().await;
        peer.reply(&json!({"id":"opening","success":true,"data":[],"is_done":true}));
        peer.read("sqlclose").await;
        let handle = peer.dispatcher.handle();
        let ping =
            tokio::spawn(async move { handle.send(Request::Ping { id: "other".into() }).await });
        peer.read("ping").await;
        assert_eq!(peer.in_flight.load(Ordering::Relaxed), 2);
        assert!(matches!(execute.await.unwrap(), Err(Error::Transport(_))));
        assert!(matches!(ping.await.unwrap(), Err(Error::Transport(_))));
        assert_eq!(peer.in_flight.load(Ordering::Relaxed), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_statement_early_drop_and_cancelled_fetch_close_once() {
        use serde_json::json;
        for fetch in [false, true] {
            let (mut peer, execute) = StatementPeer::open().await;
            peer.reply(&json!({"id":"opening","success":true,"is_done":false,"data":[{"n":1}]}));
            let rows = execute.await.unwrap().unwrap();
            if fetch {
                let collect = tokio::spawn(rows.into_dynamic());
                let more = peer.read("sqlmore").await;
                collect.abort();
                assert!(collect.await.unwrap_err().is_cancelled());
                peer.reply(&json!({"id":more["id"], "success":true,"data":[],"is_done":true}));
            } else {
                drop(rows);
            }
            let close = peer.read("sqlclose").await;
            peer.reply(&json!({"id":close["id"],"success":true}));
            peer.verify_reuse().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_statement_cancellation_before_and_during_close() {
        use serde_json::json;
        for before_reply in [true, false] {
            let (mut peer, execute) = StatementPeer::open().await;
            if before_reply {
                execute.abort();
                tokio::task::yield_now().await;
                assert!(peer.sent.try_recv().is_err(), "close overtook opening");
                // A malformed late response must not redirect cleanup to another handle.
                peer.reply(&json!({"id":"opening","success":true,"cont_id":"unrelated"}));
            } else {
                peer.reply(&json!({"id":"opening","success":true,"is_done":true,"data":[]}));
            }
            let close = peer.read("sqlclose").await;
            execute.abort();
            assert!(execute.await.unwrap_err().is_cancelled());
            peer.reply(&json!({"id":close["id"],"success":true}));
            peer.verify_reuse().await;
        }
    }

    #[tokio::test]
    async fn test_duplicate_in_flight_correlation_id_displaces_earlier_waiter() {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let in_flight = Arc::new(AtomicU32::new(0));
        let dispatcher = Dispatcher::spawn(
            Box::pin(ChannelTransport { out_tx, in_rx }),
            Arc::clone(&in_flight),
        );
        let h1 = dispatcher.handle();
        let h2 = dispatcher.handle();

        let first =
            tokio::spawn(async move { h1.send(Request::Ping { id: "dup-1".into() }).await });
        // Wait until the first request has been written to the transport.
        let _ = out_rx.recv().await.expect("first frame");

        let second =
            tokio::spawn(async move { h2.send(Request::Ping { id: "dup-1".into() }).await });
        // Wait until the duplicate request has been written to the transport.
        let _ = out_rx.recv().await.expect("second frame");

        // The displaced first waiter must fail with an explicit Internal error,
        // and `in_flight` must remain 1 (aligned with `pending.len()`).
        let first_err = first.await.expect("join first").expect_err("displaced");
        assert!(matches!(
            first_err,
            Error::Internal(ref msg) if msg == "duplicate in-flight request correlation id"
        ));
        pretty_assertions::assert_eq!(in_flight.load(Ordering::Relaxed), 1);

        // Delivering the response resolves the second waiter and returns `in_flight` to 0.
        in_tx
            .send(Ok(Bytes::from_static(
                b"{\"id\":\"dup-1\",\"success\":true}",
            )))
            .expect("send reply");
        let second_resp = second.await.expect("join second").expect("second ok");
        assert!(matches!(second_resp, Response::Pong { id } if id == "dup-1"));
        pretty_assertions::assert_eq!(in_flight.load(Ordering::Relaxed), 0);

        // Exercise ChannelTransport::poll_close as well.
        let mut dummy = ChannelTransport {
            out_tx: mpsc::unbounded_channel().0,
            in_rx: mpsc::unbounded_channel().1,
        };
        futures::SinkExt::close(&mut dummy)
            .await
            .expect("close dummy channel transport");
    }
}
