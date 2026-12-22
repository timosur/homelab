//! TCP trigger: a raw-TCP wake-on-connect listener (port of
//! `wol_proxy/ssh.py` `SshTargetListener`, protocol-agnostic).
//!
//! Every accepted connection acquires a [`SessionGate`] claim, probes the
//! target, wakes the configured node (single-flight through [`Node::wake`],
//! so concurrent clients share one wake) and buffers client bytes up to
//! `maxBufferBytes` while waiting. Then it pipes both directions with correct
//! half-close: an EOF in one direction shuts down the write side of the other
//! and keeps the opposite direction open.
//!
//! Every byte in either direction (SSH keepalives too) touches the
//! per-session idle clock and the node's `ActivityTracker`, so an open TCP
//! session counts as activity for the coordinator. A session silent for
//! `idleTimeoutMinutes` releases its claim but stays connected — a session
//! still connecting (probing or waking) is exempt; the next byte
//! re-acquires the claim before it is forwarded, and the connection is closed
//! when that fails. Claims, activity accounting and the in-flight session
//! gauge are released exactly once through RAII guards, on errors and on task
//! cancellation alike: a release that fails — or that belongs to a cancelled
//! session — is retried by the gate-owned release queue, and the idle watcher
//! reconciles the gate's durable state with the live session count on an
//! interval and once at shutdown.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

use crate::activity::{ActivityTracker, InMemoryActivity};
use crate::config::{parse_target_addr, ListenAddr, TcpTriggerConfig};
use crate::gate::{GateError, ReleaseQueue, SessionClaim, SessionGate};
use crate::metrics::TcpMetricsHandle;
use crate::node::{Node, WakeError};

/// Chunk size of the pump copies (`SSH_CHUNK_SIZE` in `wol_proxy/ssh.py`).
const CHUNK_SIZE: usize = 32768;
/// Read chunk size while buffering client bytes during the wake wait.
const WAIT_READ_CHUNK: usize = 4096;
/// Poll interval while the woken target is not reachable yet
/// (`WAKE_POLL_SECONDS` in Python; readiness polling itself lives in
/// `Node::wake`).
const WAKE_POLL: std::time::Duration = std::time::Duration::from_secs(3);
/// How often the idle watcher scans the sessions (`IDLE_CHECK_SECONDS`).
const IDLE_CHECK: std::time::Duration = std::time::Duration::from_secs(30);
/// After one side half-closes, the other direction is given this long before
/// a silent session ends (`HALF_CLOSE_DRAIN_SECONDS` in Python).
pub const HALF_CLOSE_DRAIN: std::time::Duration = std::time::Duration::from_secs(30);
/// Default graceful-drain timeout when no `shutdown` section is configured.
pub const DEFAULT_DRAIN: std::time::Duration = std::time::Duration::from_secs(30);
/// Poll interval of the shutdown drain loop.
const DRAIN_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Timing knobs. The defaults come from the configuration and the constants
/// above; tests inject short values.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// A session releases its claim after this much byte silence.
    pub idle_timeout: std::time::Duration,
    /// How often the idle watcher scans the sessions.
    pub idle_check: std::time::Duration,
    /// Poll interval while waiting for a woken target.
    pub wake_poll: std::time::Duration,
    /// How long the remaining direction may run after a half-close.
    pub half_close_drain: std::time::Duration,
    /// How long the flush of the bytes buffered during the wake may take
    /// before the session ends.
    pub flush_timeout: std::time::Duration,
    /// How long one gate call (acquire, release, reconcile) may take before
    /// it counts as `Unavailable`. The whole lock+call of every gate path is
    /// bounded by twice this (the overall budget also covers the wait for the
    /// gate mutex), so a stuck gate never stalls a caller indefinitely.
    pub gate_timeout: std::time::Duration,
    /// How often the idle watcher reconciles the gate's durable state.
    pub reconcile_interval: std::time::Duration,
}

impl Timing {
    pub fn from_config(config: &TcpTriggerConfig) -> Timing {
        Timing {
            idle_timeout: std::time::Duration::from_secs(config.idle_timeout_minutes * 60),
            idle_check: IDLE_CHECK,
            wake_poll: WAKE_POLL,
            half_close_drain: HALF_CLOSE_DRAIN,
            flush_timeout: std::time::Duration::from_secs(config.flush_timeout_seconds),
            gate_timeout: std::time::Duration::from_secs(config.gate_timeout_seconds),
            reconcile_interval: std::time::Duration::from_secs(config.reconcile_interval_seconds),
        }
    }
}

/// Bind and serve one TCP trigger listener until it is shut down.
///
/// The listener stops accepting when `shutdown` fires (one broadcast per
/// process; the receiver is owned by this listener) and lets the existing
/// sessions run for up to `drain`, then ends them and returns.
pub async fn serve(
    config: TcpTriggerConfig,
    node: Node,
    activity: Arc<InMemoryActivity>,
    gate: Arc<dyn SessionGate>,
    drain: std::time::Duration,
    shutdown: tokio::sync::broadcast::Receiver<()>,
) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind(&config.listen)
        .await
        .map_err(|err| format!("cannot bind tcp trigger {}: {err}", config.listen))?;
    let addr = listener
        .local_addr()
        .map_err(|err| format!("tcp trigger {}: {err}", config.listen))?;
    tracing::info!(addr = %addr, node = %node.name(), "tcp trigger listening");
    let shared = Shared::new(config, node, activity, gate);
    run_listener(listener, shared, drain, wait_shutdown(shutdown)).await
}

/// The shutdown future of one listener: the broadcast receiver mapped to
/// `()` and boxed so `run_listener` can re-poll it across loop iterations
/// (`Pin<Box<...>>` is `Unpin`, the plain async block is not).
fn wait_shutdown(
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) -> impl std::future::Future<Output = ()> + Unpin {
    Box::pin(async move {
        let _ = shutdown.recv().await;
    })
}

/// Everything the session tasks and the idle watcher share.
#[derive(Clone)]
struct Shared {
    config: TcpTriggerConfig,
    node: Node,
    activity: Arc<InMemoryActivity>,
    gate: Arc<dyn SessionGate>,
    /// The live-session budget of this listener: one permit per session,
    /// released by the session's keeper. A connection over the budget is
    /// rejected instead of waiting.
    slots: Arc<tokio::sync::Semaphore>,
    /// Last-resort release path for cancelled sessions and failed releases.
    release: ReleaseQueue,
    /// Serialises every gate call of this listener (acquire, release,
    /// reconcile, queue workers): the gate sees one call at a time, so a
    /// reconcile can never race a session's claim bookkeeping. Held only
    /// around the individual gate call — never across a backoff sleep — and
    /// always innermost (a session's `op` lock is taken first), so the lock
    /// order is fixed and deadlock-free. The serialisation is a deliberate
    /// throughput limit: every caller bounds its whole lock+call by an
    /// overall budget (two gate timeouts) and treats an elapsed budget as
    /// `Unavailable`, so one stuck gate call cannot stall the listener
    /// indefinitely.
    gate_mutex: Arc<tokio::sync::Mutex<()>>,
    /// Claims taken out of their session whose release is in flight: taken
    /// before the gate call (so the gap between the take and the call counts
    /// as live), handed to the retry queue or confirmed released (then the
    /// count drops and the queue depth or nothing carries it). The reconcile
    /// counts them with the held and the queued claims: the gate holds every
    /// one of them until its release completes.
    releasing: Arc<AtomicUsize>,
    /// Injectable timing knobs (tests); the lock is never held across an
    /// await.
    timing: Arc<StdMutex<Timing>>,
    table: Arc<SessionTable>,
    metrics: TcpMetricsHandle,
}

impl Shared {
    fn new(
        config: TcpTriggerConfig,
        node: Node,
        activity: Arc<InMemoryActivity>,
        gate: Arc<dyn SessionGate>,
    ) -> Shared {
        let metrics = TcpMetricsHandle::new(&config.listen);
        let timing = Arc::new(StdMutex::new(Timing::from_config(&config)));
        let gate_mutex = Arc::new(tokio::sync::Mutex::new(()));
        // The retry workers read the live timing knobs per attempt, like
        // every other gate path (the tests inject their own timing after
        // construction).
        let gate_timeout = {
            let timing = Arc::clone(&timing);
            move || {
                timing
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .gate_timeout
            }
        };
        let release = ReleaseQueue::spawn(
            Arc::clone(&gate),
            gate_timeout,
            metrics.clone(),
            Arc::clone(&gate_mutex),
        );
        let slots = Arc::new(tokio::sync::Semaphore::new(config.max_sessions));
        Shared {
            config,
            node,
            activity,
            gate,
            slots,
            release,
            gate_mutex,
            releasing: Arc::new(AtomicUsize::new(0)),
            timing,
            table: Arc::new(SessionTable::default()),
            metrics,
        }
    }

    fn timing(&self) -> Timing {
        *self.timing.lock().unwrap_or_else(|err| err.into_inner())
    }
}

/// The live sessions of one listener; the idle watcher scans them.
#[derive(Default)]
struct SessionTable {
    sessions: StdMutex<Vec<Arc<Session>>>,
}

impl SessionTable {
    fn register(&self, session: &Arc<Session>) {
        self.sessions
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(Arc::clone(session));
    }

    fn remove(&self, session: &Arc<Session>) {
        self.sessions
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .retain(|live| !Arc::ptr_eq(live, session));
    }

    fn snapshot(&self) -> Vec<Arc<Session>> {
        self.sessions
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }
}

/// One accepted client connection.
struct Session {
    shared: Shared,
    peer: String,
    /// The current claim, if any. The lock is never held across an await.
    claim: StdMutex<Option<SessionClaim>>,
    /// Serializes the claim operations of this session, so a byte that
    /// arrives while an idle release is in flight waits for it and then
    /// re-acquires instead of being forwarded without a claim. The idle
    /// watcher takes it with `try_lock` and skips a busy session.
    op: tokio::sync::Mutex<()>,
    /// Time of the last byte in either direction (the idle clock).
    last_activity: StdMutex<std::time::Instant>,
    /// Set once the endpoint is reachable and the session is pipe-bound:
    /// a session still connecting (probe/wake) is exempt from the idle
    /// release, however long the wake takes.
    serving: AtomicBool,
    /// Set when the session task ends (keeper drop, cancellation included):
    /// no further claim is acquired for this session, so a pump that was
    /// already scheduled cannot re-acquire after the release.
    closed: AtomicBool,
}

impl Session {
    fn new(shared: Shared, peer: String) -> Session {
        Session {
            shared,
            peer,
            claim: StdMutex::new(None),
            op: tokio::sync::Mutex::new(()),
            last_activity: StdMutex::new(std::time::Instant::now()),
            serving: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }
    }

    /// Every byte in either direction touches the idle clock and the node's
    /// activity tracker.
    fn touch(&self) {
        *self
            .last_activity
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = std::time::Instant::now();
        self.shared.activity.touch(self.shared.node.name());
    }

    fn last_activity(&self) -> std::time::Instant {
        *self
            .last_activity
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn age(&self) -> std::time::Duration {
        self.last_activity().elapsed()
    }

    fn held(&self) -> bool {
        self.claim
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_some()
    }

    /// The connecting phase ends when the endpoint is reachable: from here
    /// on the session is pipe-bound and may idle-release.
    fn begin_serving(&self) {
        self.serving.store(true, Ordering::SeqCst);
    }

    /// Whether the session left the connecting phase and may idle-release.
    fn serving(&self) -> bool {
        self.serving.load(Ordering::SeqCst)
    }

    /// Acquire the claim when this session does not hold one (a no-op while
    /// held). Called before the first byte and before every forwarded byte
    /// after an idle release. A closed session never re-acquires; the gate
    /// call is bounded by the gate timeout, whose elapse counts as
    /// unavailable.
    async fn ensure_claim(&self) -> Result<(), GateError> {
        let _op = self.op.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            return Err(GateError::Unavailable("the session is closing".to_string()));
        }
        if self.held() {
            return Ok(());
        }
        let gate_timeout = self.shared.timing().gate_timeout;
        // The whole lock+call runs under the overall budget of `gate_call`
        // (the gate timeout bounds the call, the overall budget the mutex
        // wait too): a stuck gate mutex ends the wait with `Unavailable`
        // instead of stalling this session forever. The claim enters the
        // session before the gate mutex drops — a reconcile that takes the
        // mutex next counts this session as a holder, so a claim granted
        // while a reconcile waits can never slip under its count.
        let result = gate_call(
            gate_timeout,
            &self.shared.gate_mutex,
            async {
                let result = self.shared.gate.acquire(self.shared.node.name()).await;
                if let Ok(claim) = &result {
                    *self.claim.lock().unwrap_or_else(|err| err.into_inner()) = Some(claim.clone());
                }
                result
            },
            "acquire",
        )
        .await;
        match result {
            Ok(Ok(_)) => {
                self.shared
                    .activity
                    .request_started(self.shared.node.name());
                Ok(())
            }
            Ok(Err(err)) | Err(err) => Err(err),
        }
    }

    /// Release the claim of a session idle past the threshold; the session
    /// stays connected. The `op` lock is taken with `try_lock`: a session
    /// busy in a gate call is skipped, so one hung session never stalls the
    /// watcher for the others. Returns whether a claim was released.
    async fn release_if_idle(&self) -> bool {
        let Ok(_op) = self.op.try_lock() else {
            return false;
        };
        // A session still connecting (probe/wake) keeps its claim however
        // long the wake takes; the idle release starts once it serves.
        if !self.serving() || !self.held() || self.age() < self.shared.timing().idle_timeout {
            return false;
        }
        tracing::info!(
            node = %self.shared.node.name(),
            peer = %self.peer,
            "releasing the claim of an idle session; the connection stays open"
        );
        self.release_claim().await;
        self.shared.metrics.idle_release();
        true
    }

    /// Take the claim and release it at the gate (bounded by the gate
    /// timeout), accounting the finished activity. A failed, timed-out or
    /// cancelled release is handed to the retry queue, so no path loses the
    /// claim: the [`PendingRelease`] guard owns it until the release result
    /// is seen and queues it on every path that is not a success, task
    /// cancellation included.
    async fn release_claim(&self) {
        // The claim counts as releasing before it leaves the session: the
        // reconcile counts held + releasing + queued claims, so the claim
        // is never uncounted between the take and the release result.
        self.shared.releasing.fetch_add(1, Ordering::SeqCst);
        let Some(claim) = self.take_claim() else {
            self.shared.releasing.fetch_sub(1, Ordering::SeqCst);
            return;
        };
        tracing::debug!(
            node = %self.shared.node.name(),
            peer = %self.peer,
            claim = %claim.id(),
            "releasing the session claim"
        );
        let mut pending = PendingRelease::new(claim, &self.shared);
        let gate_timeout = self.shared.timing().gate_timeout;
        // The whole lock+call runs under the overall budget of `gate_call`:
        // a stuck gate mutex ends the wait with `Unavailable` (the guard
        // queues the claim for the retry queue) instead of stalling this
        // release forever.
        let result = gate_call(
            gate_timeout,
            &self.shared.gate_mutex,
            self.shared.gate.release(pending.claim().clone()),
            "release",
        )
        .await;
        match result {
            Ok(Ok(())) => pending.disarm(),
            // A `Denied` verdict is a policy decision: retrying would not
            // change the outcome, so the claim is dropped here instead of
            // being re-queued — the gate's next reconcile heals its durable
            // state. (The retry queue treats a `Denied` the same way.)
            Ok(Err(GateError::Denied(err))) => {
                tracing::warn!(
                    node = %self.shared.node.name(),
                    peer = %self.peer,
                    claim = %pending.claim().id(),
                    error = %err,
                    "the gate denied the claim release; dropping the claim (the reconcile heals the state)"
                );
                pending.disarm();
            }
            // The normal-close and idle-release paths await the release; a
            // failure (or a timeout) falls back to the retry queue — the
            // guard's `Drop` queues the claim and counts the retry, so the
            // cancelled path is covered by the same mechanism.
            Ok(Err(err)) | Err(err) => {
                tracing::warn!(
                    node = %self.shared.node.name(),
                    peer = %self.peer,
                    claim = %pending.claim().id(),
                    error = %err,
                    "the claim release failed; the retry queue takes over"
                );
            }
        }
    }

    /// Take the held claim (if any) and account the finished activity.
    /// Callable from any thread and from `Drop`.
    fn take_claim(&self) -> Option<SessionClaim> {
        let claim = self
            .claim
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        if claim.is_some() {
            self.shared
                .activity
                .request_finished(self.shared.node.name());
        }
        claim
    }

    /// Probe the target and wake the node until it is reachable, reading and
    /// buffering client bytes meanwhile. Bytes over `maxBufferBytes` stop
    /// being read so TCP applies backpressure instead of dropping data; the
    /// buffered bytes are flushed to the target in order before the pipe
    /// starts. A client disconnect ends the session and aborts the wait.
    async fn connect_watching_client(
        &self,
        stream: &mut TcpStream,
    ) -> Result<(TcpStream, Vec<u8>), ServeErr> {
        let config = self.shared.config.clone();
        let target =
            parse_target_addr(&config.target, "tcp trigger target").map_err(ServeErr::Reject)?;
        let probe_timeout = std::time::Duration::from_secs(config.probe_timeout_seconds);
        let wake_timeout = std::time::Duration::from_secs(config.wake_timeout_seconds);
        let poll = self.shared.timing().wake_poll;
        let node = self.shared.node.clone();
        let mut buffer: Vec<u8> = Vec::new();
        let mut scratch = [0u8; WAIT_READ_CHUNK];

        // The wait runs in its own task; the `AbortOnDrop` guard aborts it
        // when this session ends (client disconnect, cancelled session,
        // budget used up), so no wait task outlives its session. A wake a
        // client gave up on is harmless: `Node` releases its joiners with
        // `WakeError::Interrupted` and the next caller wakes the node
        // again. The boxed outer future adds the hard budget of the whole
        // wait (it must not block on a slow `Node::wake` chain); the task's
        // own deadline ends its reachability polling.
        let mut wait = AbortOnDrop(tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + wake_timeout;
            // Probe first; once the target refuses and the budget remains,
            // wake the node (single-flight) and poll until the deadline.
            if let Some(stream) = probe_target(&target, probe_timeout).await {
                return Ok(stream);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Wait::Timeout);
            }
            match node.wake().await {
                Ok(()) => {
                    // Woken: poll the target until the deadline.
                    loop {
                        let remaining =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() {
                            return Err(Wait::Timeout);
                        }
                        tokio::time::sleep(remaining.min(poll)).await;
                        if let Some(stream) = probe_target(&target, probe_timeout).await {
                            return Ok(stream);
                        }
                    }
                }
                // A failed wake chain is client-visible right away.
                Err(WakeError::Failed(reason)) => Err(Wait::Failed(reason)),
                // The node's own wake timeout or an interrupted wake: the
                // client sees the same "not reachable" rejection.
                Err(WakeError::Timeout(_) | WakeError::Interrupted) => Err(Wait::Timeout),
            }
        }));
        // Boxed so the select below can re-poll it across loop iterations.
        // Declared after the guard so it is dropped (and the borrow of the
        // handle released) before the guard aborts it.
        let mut wait: WaitFuture<'_> = Box::pin(tokio::time::timeout(wake_timeout, &mut wait.0));
        let metrics = self.shared.metrics.clone();
        let node_name = self.shared.node.name().to_string();

        let outcome = loop {
            // Read only while the buffer has room: at the limit the read
            // stops and TCP applies backpressure (no data is dropped). The
            // guard is a plain bool so the read future can be built fresh
            // every iteration without borrowing conflicts.
            let full = buffer.len() >= config.max_buffer_bytes;
            tokio::select! {
                outcome = &mut wait => break match outcome {
                    // The hard wake budget ran out, or the wait task's own
                    // deadline ended its polling: one rejection, one counter.
                    Err(_) | Ok(Ok(Err(Wait::Timeout))) => {
                        metrics.wake_timeout();
                        Err(wake_timeout_reject(&config, &node_name))
                    }
                    Ok(Ok(Ok(stream))) => Ok((stream, std::mem::take(&mut buffer))),
                    Ok(Ok(Err(Wait::Failed(reason)))) => Err(ServeErr::Reject(format!(
                        "wol-proxy: failed to wake {node_name}: {reason}"
                    ))),
                    // The wait task itself failed: the session ends without
                    // a banner.
                    Ok(Err(_)) => Err(ServeErr::Io(std::io::Error::other(
                        "the wake wait task ended unexpectedly",
                    ))),
                },
                read = stream.read(&mut scratch), if !full => match read {
                    Ok(0) => break Err(ServeErr::ClientGone),
                    Ok(n) => {
                        buffer.extend_from_slice(&scratch[..n]);
                        // Buffered bytes are activity too: they keep the
                        // idle clock fresh while the node wakes.
                        self.touch();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break Err(ServeErr::ClientGone),
                },
            }
        };
        outcome
    }
}

/// The rejection the client sees when the node did not become reachable
/// within the wake budget: the outer hard timeout and the wait task's own
/// deadline produce the same message.
fn wake_timeout_reject(config: &TcpTriggerConfig, node_name: &str) -> ServeErr {
    ServeErr::Timeout(format!(
        "wol-proxy: {node_name} did not become reachable within {}s",
        config.wake_timeout_seconds
    ))
}

/// Run a gate call bounded by the gate timeout *and* by an overall budget
/// (`2 × gate_timeout`) that also covers the wait for the gate mutex. Every
/// gate call of a listener is serialised behind the mutex, so one stuck
/// caller would otherwise stall every other caller indefinitely; the overall
/// budget ends the wait with `Unavailable` (the client is told to try again)
/// instead. The mutex itself is held only around the call, never across the
/// timeout — a timed-out caller releases it for the next one.
async fn gate_call<T, F>(
    gate_timeout: std::time::Duration,
    gate_mutex: &tokio::sync::Mutex<()>,
    call: F,
    what: &str,
) -> Result<T, GateError>
where
    F: std::future::Future<Output = T> + Send,
    T: Send,
{
    let overall = gate_timeout * 2;
    match tokio::time::timeout(overall, async {
        let _gate = gate_mutex.lock().await;
        match tokio::time::timeout(gate_timeout, call).await {
            Ok(result) => Ok(result),
            Err(_) => Err(GateError::Unavailable(format!(
                "the gate {what} call timed out"
            ))),
        }
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(GateError::Unavailable(format!(
            "the gate {what} call did not complete; the gate is busy"
        ))),
    }
}

/// Aborts the wrapped task when the guard drops: a background task must
/// never outlive the session that spawned it.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

/// The session task handles of one listener, abort-on-drop: the normal drain
/// path empties the list (every task ends, aborted or not) before dropping
/// it, so the `Drop` aborts only what a hard stop leaves behind — a stuck
/// session must not outlive the listener that owns it.
struct SessionHandles(StdMutex<Vec<tokio::task::JoinHandle<()>>>);

impl SessionHandles {
    /// Record a spawned session task. The list is kept bounded: handles of
    /// tasks that already ended are dropped.
    fn push(&self, handle: tokio::task::JoinHandle<()>) {
        let mut tasks = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if tasks.len() >= 64 {
            tasks.retain(|handle| !handle.is_finished());
        }
        tasks.push(handle);
    }

    /// Take and forget the handles (the normal drain path): the `Drop` abort
    /// no longer touches them.
    fn take(&self) -> Vec<tokio::task::JoinHandle<()>> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|err| err.into_inner()))
    }
}

impl Drop for SessionHandles {
    fn drop(&mut self) {
        let tasks = std::mem::take(&mut *self.0.lock().unwrap_or_else(|err| err.into_inner()));
        for handle in tasks {
            handle.abort();
        }
    }
}

/// A claim taken out of a session whose release is being awaited: when the
/// awaiting task is cancelled mid-release (drain, hard stop), the guard
/// hands the claim to the retry queue instead of losing it. Disarm once the
/// release succeeded — with no await point between the release result and
/// the disarm, so cancellation cannot slip in.
struct PendingRelease<'a> {
    claim: Option<SessionClaim>,
    shared: &'a Shared,
}

impl<'a> PendingRelease<'a> {
    fn new(claim: SessionClaim, shared: &'a Shared) -> Self {
        PendingRelease {
            claim: Some(claim),
            shared,
        }
    }

    /// The claim the guard holds: cloned into the release future, logged on
    /// the failure paths, queued by `Drop` on every path that is not a
    /// success.
    fn claim(&self) -> &SessionClaim {
        self.claim
            .as_ref()
            .expect("the guard holds the claim until it is disarmed")
    }

    /// The claim is resolved without the retry queue — the release succeeded,
    /// or the gate denied it (a policy decision the reconcile heals): the
    /// guard will no longer queue the claim, and the in-flight count drops.
    fn disarm(&mut self) {
        self.claim = None;
        self.shared.releasing.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for PendingRelease<'_> {
    fn drop(&mut self) {
        if let Some(claim) = self.claim.take() {
            self.shared.metrics.release_retry();
            // The serial disambiguates this instance from a repeated release
            // of the same claim id (the retry queue re-offers it).
            tracing::warn!(
                node = %self.shared.node.name(),
                claim = %claim.id(),
                serial = claim.serial(),
                "the claim release did not complete; the retry queue takes over"
            );
            self.shared.release.queue(claim);
            // The queue's pending count carries the claim from here on: the
            // in-flight count drops after the hand-off, so the claim is
            // never uncounted for the reconcile.
            self.shared.releasing.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Why the wake wait ended.
enum Wait {
    Timeout,
    Failed(String),
}

/// The hard-budget wrapper of the wake wait: boxed because `Timeout` is
/// `!Unpin` and has no `as_mut`, while `Pin<Box<dyn Future>>` is `Unpin` and
/// can be re-polled across `select!` iterations. The `'a` lifetime lets the
/// wrapper borrow the `AbortOnDrop` guard's join handle across iterations.
type WaitFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    Result<Result<TcpStream, Wait>, tokio::task::JoinError>,
                    tokio::time::error::Elapsed,
                >,
            > + Send
            + 'a,
    >,
>;

/// One probe connection attempt to the trigger target: `Some` as soon as the
/// target accepts connections.
async fn probe_target(
    target: &ListenAddr,
    probe_timeout: std::time::Duration,
) -> Option<TcpStream> {
    match tokio::time::timeout(
        probe_timeout,
        TcpStream::connect((target.host.as_str(), target.port)),
    )
    .await
    {
        Ok(Ok(stream)) => Some(stream),
        _ => None,
    }
}

/// Why a session ended; `Timeout` and `Reject` carry the message the client
/// sees (the configured `rejectBanner` replaces it when set).
enum ServeErr {
    /// The client gets the configured banner.
    Reject(String),
    /// The wake budget ran out; also counted as a wake timeout.
    Timeout(String),
    /// The client disconnected before the endpoint became reachable.
    ClientGone,
    Io(std::io::Error),
}

impl From<std::io::Error> for ServeErr {
    fn from(err: std::io::Error) -> ServeErr {
        ServeErr::Io(err)
    }
}

/// A pump direction as a future polled inside `pipe`: boxed and pinned so
/// the select loop below re-polls it across iterations (like `WaitFuture`).
type PumpFuture = std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>;

/// A flush future as [`flush_early`] drives it: boxed and pinned so the
/// select loop re-polls it across iterations while the flush stays in
/// progress — dropping it mid-write loses the offset accounting. The
/// lifetime ties it to the writer and buffer borrows of the call.
type FlushFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send + 'a>>;

/// Flush the bytes buffered during the wake, watching the client and
/// bounded by `flush_timeout`. `Ok(())`: the bytes went out (or there were
/// none). `Err`: end the session — the client reset, the write failed or
/// the budget ran out.
///
/// The write future is created once and re-polled, so its offset survives
/// every select iteration. A client half-close (EOF) stops the watching —
/// the client is done sending, but the flush and the reply path continue;
/// a reset ends the session. Bytes the client sends during the flush go
/// into `prepend`; the pump writes them before its own reads, after the
/// early bytes, so the stream order is kept.
async fn flush_early(
    session: &Session,
    writer: &mut OwnedWriteHalf,
    client_read: &mut OwnedReadHalf,
    early: &[u8],
    prepend: &mut Vec<u8>,
) -> std::io::Result<()> {
    // The deadline is absolute: bytes during the flush must not slide it.
    let deadline = tokio::time::Instant::now() + session.shared.timing().flush_timeout;
    let mut write: FlushFuture<'_> = Box::pin(async move {
        if early.is_empty() {
            return Ok(());
        }
        writer.write_all(early).await?;
        writer.flush().await
    });
    let mut scratch = [0u8; CHUNK_SIZE];
    let mut client_done = false;
    loop {
        tokio::select! {
            read = client_read.read(&mut scratch), if !client_done => match read {
                // Half-close: the client is done sending; the flush (and
                // the reply path) continues.
                Ok(0) => client_done = true,
                // A reset ends the session: no further byte would have
                // anywhere to go.
                Err(_) => {
                    return Err(std::io::Error::other(
                        "the client disconnected during the early-byte flush",
                    ));
                }
                Ok(n) => {
                    // Bytes during the flush must not be lost: they join
                    // the stream after the early bytes.
                    session.touch();
                    prepend.extend_from_slice(&scratch[..n]);
                }
            },
            flushed = &mut write => {
                if let Err(err) = flushed.as_ref() {
                    tracing::warn!(
                        node = %session.shared.node.name(),
                        peer = %session.peer,
                        error = %err,
                        "flushing the bytes buffered during the wake failed; ending the session"
                    );
                }
                return flushed;
            }
            // The flush budget is spent: end the session rather than stall
            // on a wedged target.
            _ = tokio::time::sleep_until(deadline) => {
                tracing::warn!(
                    node = %session.shared.node.name(),
                    peer = %session.peer,
                    timeout_seconds = session.shared.timing().flush_timeout.as_secs(),
                    "the early-byte flush stalled; ending the session"
                );
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the early-byte flush stalled",
                ));
            }
        }
    }
}

/// Flush the bytes buffered during the wake, then pump both directions with
/// half-close. Ends when either direction breaks, both end cleanly, or a
/// half-closed session stays silent for `half_close_drain`. The client and
/// target sockets close when the last halves drop.
///
/// The pumps run as futures inside this task, never as spawned tasks: when
/// the session task is cancelled (drain, any abort) the pump futures drop
/// with it and the sockets close. A spawned pump would outlive the session,
/// keep the sockets (an fd leak) and re-acquire a claim that the session
/// already released.
async fn pipe(session: Arc<Session>, client: TcpStream, endpoint: TcpStream, early: Vec<u8>) {
    // Split into owned halves; each pump owns one read and one write half,
    // so an EOF shuts down only the write side of the other direction.
    let (mut client_read, client_write) = client.into_split();
    let (target_read, mut target_write) = endpoint.into_split();

    // The bytes the client sent while the node woke arrive first, in order
    // (SSH clients speak first, so they must arrive first). The flush
    // watches the client (a reset ends the session) and is bounded by the
    // flush timeout; bytes the client sends during the flush are kept and
    // forwarded after the early bytes, in order.
    let mut prepend = Vec::new();
    if session.ensure_claim().await.is_err() {
        session.shared.metrics.reacquire_failed();
        return;
    }
    if flush_early(
        &session,
        &mut target_write,
        &mut client_read,
        &early,
        &mut prepend,
    )
    .await
    .is_err()
    {
        return;
    }

    // The client→target pump reads the client and writes the target: it
    // writes the bytes kept from the flush phase first, in order.
    let client_to_target: PumpFuture = Box::pin(pump_with_head(
        Arc::clone(&session),
        client_read,
        target_write,
        prepend,
    ));
    let target_to_client: PumpFuture =
        Box::pin(pump(Arc::clone(&session), target_read, client_write));
    wait_pumps(&session, client_to_target, target_to_client).await;
    // Returning (or being cancelled) drops whichever pump is still running,
    // ending it together with the sockets it holds.
}

/// Wait for both pumps. When one ends cleanly (half-close) the other keeps
/// running while it stays active; a drain window of silence ends the session
/// (`_pipe` in `wol_proxy/ssh.py`). The window is armed at the start of
/// every iteration: when it elapses, activity during the window slides it (a
/// fresh window next iteration), silence ends it.
///
/// The pumps are taken by value: the select below re-polls them across
/// iterations, and a `&mut PumpFuture` parameter would be moved out on the
/// first one. They drop when this function returns — the session is over.
async fn wait_pumps(
    session: &Session,
    mut client_to_target: PumpFuture,
    mut target_to_client: PumpFuture,
) {
    let mut done: [Option<bool>; 2] = [None, None];
    loop {
        if done.iter().all(Option::is_some) {
            break;
        }
        let half_closed = done.iter().any(Option::is_some);
        let mark = session.last_activity();
        tokio::select! {
            outcome = &mut client_to_target, if done[0].is_none() => {
                done[0] = Some(outcome);
            }
            outcome = &mut target_to_client, if done[1].is_none() => {
                done[1] = Some(outcome);
            }
            () = async {
                if half_closed {
                    tokio::time::sleep(session.shared.timing().half_close_drain).await;
                } else {
                    // Without a half-close, only a pump outcome matters.
                    std::future::pending::<()>().await;
                }
            } => {
                // Half-closed and the drain window passed: end the session
                // when the remaining direction went silent; bytes during
                // the window slide it.
                if session.last_activity() == mark {
                    break;
                }
            }
        }
        if done.contains(&Some(false)) {
            break;
        }
    }
}

/// One pump direction: `true` for a clean EOF, `false` when the session must
/// end (write error or reset).
async fn pump(session: Arc<Session>, reader: OwnedReadHalf, writer: OwnedWriteHalf) -> bool {
    pump_with_head(session, reader, writer, Vec::new()).await
}

/// One pump direction with a head: `head` (the bytes the client sent during
/// the early flush) is written out first, in order, before the pump reads.
async fn pump_with_head(
    session: Arc<Session>,
    mut reader: OwnedReadHalf,
    mut writer: OwnedWriteHalf,
    mut head: Vec<u8>,
) -> bool {
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        // The head bytes (the client's bytes kept from the early flush) go
        // out first, under a claim like every forwarded byte; a failed
        // re-acquire ends the session without forwarding them.
        if !head.is_empty() {
            if session.ensure_claim().await.is_err() {
                session.shared.metrics.reacquire_failed();
                return false;
            }
            if writer.write_all(&head).await.is_err() || writer.flush().await.is_err() {
                return false;
            }
            session.shared.metrics.bytes(head.len() as u64);
            head = Vec::new();
        }
        match reader.read(&mut buf).await {
            Ok(0) => {
                // Clean EOF: shut down the write side of the other direction
                // and keep the opposite direction open (`_pump` in Python).
                let _ = writer.shutdown().await;
                return true;
            }
            Ok(n) => {
                // Every byte, keepalives included, is activity: it touches
                // the idle clock and the node's activity tracker.
                session.touch();
                // After an idle release the next byte re-acquires the claim
                // before it is forwarded; a failed re-acquire ends the
                // session without forwarding.
                if session.ensure_claim().await.is_err() {
                    session.shared.metrics.reacquire_failed();
                    return false;
                }
                if writer.write_all(&buf[..n]).await.is_err() {
                    return false;
                }
                if writer.flush().await.is_err() {
                    return false;
                }
                // Counted only after the write succeeded: a failed write
                // forwarded nothing.
                session.shared.metrics.bytes(n as u64);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

/// Writes the reject banner (or the configured replacement) and closes.
async fn write_banner(stream: &mut TcpStream, message: &str, banner: Option<&str>) {
    let text = banner.unwrap_or(message);
    let _ = stream.write_all(format!("{text}\r\n").as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// The RAII cleanup of one session task: removes it from the idle table,
/// releases a still-held claim, closes the in-flight gauge and hands the
/// session slot back — exactly once, on errors and on task cancellation
/// alike.
struct SessionKeeper {
    table: Arc<SessionTable>,
    session: Option<Arc<Session>>,
    metrics: TcpMetricsHandle,
    /// The listener slot of the session; releasing it frees the budget for
    /// the next connection. Never read: the permit exists for its `Drop`.
    #[allow(dead_code)]
    slot: tokio::sync::OwnedSemaphorePermit,
}

impl SessionKeeper {
    fn new(
        table: Arc<SessionTable>,
        session: &Arc<Session>,
        metrics: TcpMetricsHandle,
        slot: tokio::sync::OwnedSemaphorePermit,
    ) -> SessionKeeper {
        metrics.session_open();
        table.register(session);
        SessionKeeper {
            table,
            session: Some(Arc::clone(session)),
            metrics,
            slot,
        }
    }
}

impl Drop for SessionKeeper {
    fn drop(&mut self) {
        self.metrics.session_close();
        if let Some(session) = self.session.take() {
            // Close the session first: a claim operation still queued on the
            // `op` lock must not re-acquire after the release below.
            session.closed.store(true, Ordering::SeqCst);
            // The claim counts as releasing before the session leaves the
            // table and the claim leaves the session: the reconcile counts
            // held + releasing + queued claims, so the claim is never
            // uncounted across the hand-off to the retry queue.
            session.shared.releasing.fetch_add(1, Ordering::SeqCst);
            self.table.remove(&session);
            // The normal-close path already awaited the release; a claim
            // still held here belongs to a cancelled session, which cannot
            // await: hand it to the retry queue.
            if let Some(claim) = session.take_claim() {
                session.shared.release.queue(claim);
            }
            // The queue's pending count carries a queued claim from here on.
            session.shared.releasing.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// One connection: RAII bookkeeping, the session flow and the banner on
/// rejection.
async fn serve_connection(shared: Shared, session: Arc<Session>, mut stream: TcpStream) {
    // The listener budget is checked before any bookkeeping: a connection
    // over the budget is rejected with the banner (or the configured
    // replacement) and never wakes or pipes.
    let Ok(slot) = Arc::clone(&shared.slots).try_acquire_owned() else {
        shared.metrics.rejected();
        tracing::warn!(
            node = %shared.node.name(),
            peer = %session.peer,
            "rejecting tcp connection: the listener is at its session limit"
        );
        write_banner(
            &mut stream,
            "the listener is at its session limit; please try again",
            shared.config.reject_banner.as_deref(),
        )
        .await;
        return;
    };
    let _keeper = SessionKeeper::new(shared.table.clone(), &session, shared.metrics.clone(), slot);
    let mut stream = Some(stream);
    let result = match session.ensure_claim().await {
        // A policy denial passes its reason through verbatim; a transient
        // unavailability tells the client to try again.
        Err(GateError::Denied(reason)) => Err(ServeErr::Reject(reason)),
        Err(GateError::Unavailable(reason)) => {
            Err(ServeErr::Reject(format!("{reason}; please try again")))
        }
        Ok(()) => {
            // Probe and wake, buffering client bytes meanwhile.
            let connected = {
                let stream = stream.as_mut().expect("the client stream is open");
                session.connect_watching_client(stream).await
            };
            match connected {
                Err(err) => Err(err),
                Ok((endpoint, early)) => {
                    // Delivering the wake-buffered bytes is activity: the
                    // idle clock restarts before the connecting exemption
                    // ends, so a wake longer than the idle timeout cannot
                    // make the claim look stale the instant the session
                    // starts serving (and get it released before the first
                    // buffered byte goes out).
                    if !early.is_empty() {
                        session.touch();
                    }
                    // The connecting phase ends here: the session is
                    // pipe-bound and the idle release applies again.
                    session.begin_serving();
                    // Pipe both ways with half-close; the pipe owns the
                    // sockets from here on.
                    let client = stream.take().expect("the client stream is open");
                    pipe(Arc::clone(&session), client, endpoint, early).await;
                    Ok(())
                }
            }
        }
    };
    match result {
        Ok(()) => {}
        Err(ServeErr::ClientGone) => {
            tracing::info!(
                node = %shared.node.name(),
                peer = %session.peer,
                "client disconnected before the endpoint became reachable"
            );
        }
        Err(ServeErr::Io(err)) => {
            tracing::info!(
                node = %shared.node.name(),
                peer = %session.peer,
                "tcp session failed: {err}"
            );
        }
        Err(ServeErr::Reject(message)) | Err(ServeErr::Timeout(message)) => {
            shared.metrics.rejected();
            tracing::warn!(
                node = %shared.node.name(),
                peer = %session.peer,
                "rejecting tcp connection: {message}"
            );
            if let Some(stream) = stream.as_mut() {
                write_banner(stream, &message, shared.config.reject_banner.as_deref()).await;
            }
        }
    }
    // Normal end: await the release (bounded by the gate timeout; a failure
    // falls back to the retry queue). A cancelled task never gets here — its
    // keeper's `Drop` queues the claim instead.
    session.release_claim().await;
}

/// Run one bound listener: accept loop, idle watcher and graceful drain.
/// `shutdown` fires once when the process should stop accepting; it may be
/// shared by several listeners of one process.
async fn run_listener(
    listener: tokio::net::TcpListener,
    mut shared: Shared,
    drain: std::time::Duration,
    mut shutdown: impl std::future::Future<Output = ()> + Unpin,
) -> Result<(), String> {
    let tasks = SessionHandles(StdMutex::new(Vec::new()));
    // The watcher aborts on drop like the session handles: a hard stop
    // (abort_all in main) must not leave it scanning a dead listener.
    let mut watcher = AbortOnDrop(tokio::spawn(idle_watcher(shared.clone())));

    let accept = async {
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, peer) = accepted
                        .map_err(|err| format!("tcp listener accept failed: {err}"))?;
                    let peer = peer.to_string();
                    let session = Arc::new(Session::new(shared.clone(), peer.clone()));
                    tracing::info!(node = %shared.node.name(), %peer, "tcp connection accepted");
                    shared.metrics.accepted();
                    let handle = tokio::spawn(serve_connection(shared.clone(), session, stream));
                    tasks.push(handle);
                }
                () = &mut shutdown => break,
            }
        }
        Ok::<(), String>(())
    };
    let outcome = accept.await;
    // The watcher is dead before the drain: abort and join, so an in-flight
    // release of its last session has queued its claim (the guard's `Drop`)
    // before the shutdown reconcile counts. The wrapper's `Drop` covers the
    // hard stop, where this point is never reached.
    watcher.0.abort();
    let _ = (&mut watcher.0).await;

    // Drain: let the running sessions finish for `drain`, then end them.
    let deadline = tokio::time::Instant::now() + drain;
    loop {
        {
            let mut tasks_guard = tasks.0.lock().unwrap_or_else(|err| err.into_inner());
            tasks_guard.retain(|handle| !handle.is_finished());
            if tasks_guard.is_empty() {
                break;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(DRAIN_POLL).await;
    }
    // The handles are taken (forgotten) here: the drain aborts and joins
    // them itself, and the `Drop` must not abort twice — a hard stop aborts
    // through the wrapper instead.
    let remaining = tasks.take();
    for handle in &remaining {
        handle.abort();
    }
    for handle in remaining {
        let _ = handle.await;
    }
    // Let the queued claim releases finish for up to the gate timeout (a
    // timeout is not fatal: the workers keep running, bounded by the retry
    // deadline), then reconcile the gate once with the final live count —
    // the drained sessions are gone and the queue settled, so the count is
    // stable when the gate hears it.
    shared.release.shutdown(shared.timing().gate_timeout).await;
    reconcile_gate(&shared).await;
    outcome
}

/// Release the claims of sessions idle past the threshold and reconcile the
/// gate's durable state on its own interval; never dies.
///
/// The releases run strictly sequentially, on purpose: every gate call of a
/// listener is serialised behind the same `gate_mutex` anyway, so bounding
/// parallelism (or not) would not speed the scan up — it would only reorder
/// the calls and let a slow session's release head the queue. Sequential
/// order is the snapshot order, which keeps the scan's behaviour easy to
/// reason about; a wedged gate call is bounded by the overall gate-call
/// budget, so the scan cannot stall indefinitely and still reconciles after.
async fn idle_watcher(shared: Shared) {
    let mut last_reconcile = std::time::Instant::now();
    loop {
        tokio::time::sleep(shared.timing().idle_check).await;
        for session in shared.table.snapshot() {
            let _ = session.release_if_idle().await;
        }
        if last_reconcile.elapsed() >= shared.timing().reconcile_interval {
            last_reconcile = std::time::Instant::now();
            reconcile_gate(&shared).await;
        }
    }
}

/// Tell the gate the number of live claims so it repairs its durable state
/// (stage 4 sets the interlock counter to it): the sessions that hold one,
/// plus the claims whose release is in flight and the claims still queued
/// for release — the gate holds every one of them until its release
/// completes. A failed reconcile is logged; the next one (or the shutdown
/// one) retries.
async fn reconcile_gate(shared: &Shared) {
    let gate_timeout = shared.timing().gate_timeout;
    // The whole lock+call runs under the overall budget of `gate_call`: a
    // stuck gate mutex ends the wait with `Unavailable` (logged, retried by
    // the next reconcile) instead of stalling the watcher forever.
    let result = gate_call(
        gate_timeout,
        &shared.gate_mutex,
        async {
            // The live count is computed under the gate mutex: every claim
            // transition happens with the mutex held or is counted (the
            // acquire stores the claim under the mutex, a release counts as
            // releasing until it is confirmed or queued), so the count a
            // reconcile reports is the one the gate's next call observes — a
            // claim can never slip between the count and the mutex.
            let live = shared
                .table
                .snapshot()
                .iter()
                .filter(|session| session.held())
                .count()
                + shared.releasing.load(Ordering::SeqCst)
                + shared.release.pending();
            shared.gate.reconcile(shared.node.name(), live).await
        },
        "reconcile",
    )
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) | Err(err) => {
            tracing::warn!(
                node = %shared.node.name(),
                error = %err,
                "the gate reconcile failed; the next reconcile retries"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    // Ports behaviors of tests/test_ssh_listener.py (target up pipes both
    // ways, target down wakes then delivers the buffered bytes in order,
    // two concurrent clients share one wake, wake timeout rejects with the
    // banner, gate rejection never wakes, half-close in both directions,
    // buffer-limit backpressure without data loss), tests/test_ssh_sessions.py
    // (session bookkeeping on client abort, upstream reset and cancelled
    // tasks, idle claim release and re-acquire, close on failed re-acquire)
    // and tests/test_ssh_activity.py (bytes touch the node activity
    // tracker, an open session counts as activity). Config validation is
    // covered in config.rs (test_ssh_config.py).
    use super::*;
    use crate::config::{NodeConfig, WakeMethod};
    use crate::gate::{testutil::FakeGate, AlwaysAllowGate};
    use crate::metrics;
    use crate::node::Phase;
    use futures_util::future::BoxFuture;
    use std::future;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::oneshot;

    /// Short timing knobs so the tests run in milliseconds. The gate and
    /// reconcile timeouts stay generous: no test gate call hangs.
    fn timing() -> Timing {
        Timing {
            idle_timeout: Duration::from_millis(50),
            idle_check: Duration::from_millis(10),
            wake_poll: Duration::from_millis(10),
            half_close_drain: Duration::from_millis(30),
            flush_timeout: Duration::from_secs(5),
            gate_timeout: Duration::from_secs(5),
            reconcile_interval: Duration::from_secs(3600),
        }
    }

    fn trigger_config(target: String) -> TcpTriggerConfig {
        TcpTriggerConfig {
            listen: "127.0.0.1:0".to_string(),
            target,
            node: "desktop".to_string(),
            probe_timeout_seconds: 1,
            wake_timeout_seconds: 2,
            idle_timeout_minutes: 30,
            max_buffer_bytes: 65536,
            max_sessions: 256,
            flush_timeout_seconds: 10,
            gate_timeout_seconds: 10,
            reconcile_interval_seconds: 60,
            reject_banner: None,
        }
    }

    fn node_config() -> NodeConfig {
        NodeConfig {
            name: "desktop".to_string(),
            mac: "02:00:00:00:00:01".to_string(),
            broadcast: None,
            kubernetes_node: None,
            wake: vec![WakeMethod::WolUdp],
            ready: None,
            wake_timeout_seconds: 30,
            ready_poll_seconds: 1,
            sleep: None,
        }
    }

    /// A node whose wake fn sleeps `delay` then succeeds; readiness is
    /// always true (the TCP trigger probes the target itself).
    fn slow_ready_node(delay: Duration) -> Node {
        Node::with_fns(
            node_config(),
            move |_| {
                Box::pin(async move {
                    tokio::time::sleep(delay).await;
                    Ok(())
                }) as BoxFuture<'static, Result<(), String>>
            },
            |_| Box::pin(async { true }) as BoxFuture<'static, bool>,
        )
    }

    /// Bind a port and release it again: a target that is down right now and
    /// comes up when the wake fn binds it.
    fn reserved_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        port
    }

    /// An in-process target: accepts connections and runs `serve` on each.
    struct Target {
        address: String,
        connections: Arc<AtomicUsize>,
    }

    impl Target {
        async fn new<F, Fut>(serve: F) -> Target
        where
            F: Fn(TcpStream) -> Fut + Send + Sync + 'static,
            Fut: future::Future<Output = ()> + Send + 'static,
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("addr").to_string();
            let connections = Arc::new(AtomicUsize::new(0));
            let serve = Arc::new(serve);
            // The target counts its connections so tests can assert on them.
            let counter = Arc::clone(&connections);
            tokio::spawn(async move {
                while let Ok((stream, _peer)) = listener.accept().await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let serve = Arc::clone(&serve);
                    tokio::spawn(async move { serve(stream).await });
                }
            });
            Target {
                address,
                connections,
            }
        }

        fn address(&self) -> String {
            self.address.clone()
        }

        fn connection_count(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }
    }

    /// The echo endpoint of the Python tests: read chunks, write them back,
    /// until the connection ends.
    async fn echo(mut stream: TcpStream) {
        let mut buf = vec![0u8; 65536];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stream.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    /// Start a listener on an ephemeral port with the default test timing;
    /// the listener never shuts down on its own (the test ends the runtime).
    /// Returns the bound address, the shared state and the listener task.
    async fn start(
        config: TcpTriggerConfig,
        node: Node,
        gate: Arc<dyn SessionGate>,
    ) -> (
        SocketAddr,
        Shared,
        tokio::task::JoinHandle<Result<(), String>>,
    ) {
        start_with(config, node, gate, timing()).await
    }

    /// [`start`] with timing knobs the test steers (a short gate timeout or
    /// reconcile interval, for the gate tests).
    async fn start_with(
        config: TcpTriggerConfig,
        node: Node,
        gate: Arc<dyn SessionGate>,
        timing: Timing,
    ) -> (
        SocketAddr,
        Shared,
        tokio::task::JoinHandle<Result<(), String>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut config = config;
        // The metrics label follows the real bind address.
        config.listen = addr.to_string();
        let shared = Shared::new(config, node, Arc::new(InMemoryActivity::new()), gate);
        *shared.timing.lock().unwrap() = timing;
        // The listener task takes ownership; the test keeps a handle on the
        // same shared state.
        let shared_for_test = shared.clone();
        let handle = tokio::spawn(async move {
            run_listener(listener, shared, Duration::from_secs(60), future::pending()).await
        });
        (addr, shared_for_test, handle)
    }

    /// Read to EOF with a generous timeout (banner and close assertions).
    async fn read_all(stream: &mut TcpStream) -> Vec<u8> {
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut out))
            .await
            .expect("read to end")
            .expect("read");
        out
    }

    /// Poll until `check` holds; panic otherwise (test failure, not hang).
    async fn wait_until(mut check: impl FnMut() -> bool) {
        for _ in 0..1200 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition never became true");
    }

    /// The active-session gauge of `listen` reads zero (or the family was
    /// never registered because metrics were not initialised).
    fn gauge_zero(listen: &str) -> bool {
        metrics::tcp_metric_line("wol_proxy_tcp_active_sessions", listen).is_none_or(|line| {
            line.rsplit_once(' ')
                .is_some_and(|(_, value)| value.trim() == "0")
        })
    }

    /// The active-session gauge of `listen` reads exactly one: one session
    /// is live (asserted only when metrics were initialised).
    fn gauge_one(listen: &str) -> bool {
        metrics::tcp_metric_line("wol_proxy_tcp_active_sessions", listen).is_none_or(|line| {
            line.rsplit_once(' ')
                .is_some_and(|(_, value)| value.trim() == "1")
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn target_up_pipes_both_directions() {
        let target = Target::new(echo).await;
        let (addr, _shared, _handle) = start(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            Arc::new(AlwaysAllowGate),
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"hello").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 5];
        tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut out))
            .await
            .expect("echo")
            .expect("read");
        assert_eq!(&out, b"hello");
        assert!(target.connection_count() >= 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn target_down_wakes_then_delivers_buffered_bytes_in_order() {
        // The target is down; the wake fn brings it up after a delay. The
        // client bytes sent while waiting must arrive in order.
        let port = reserved_port();
        let node = Node::with_fns(
            node_config(),
            move |_| {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                        .await
                        .expect("target comes up");
                    tokio::spawn(async move {
                        while let Ok((stream, _peer)) = listener.accept().await {
                            tokio::spawn(echo(stream));
                        }
                    });
                    Ok(())
                }) as BoxFuture<'static, Result<(), String>>
            },
            |_| Box::pin(async { true }) as BoxFuture<'static, bool>,
        );
        let (addr, _shared, _handle) = start(
            trigger_config(format!("127.0.0.1:{port}")),
            node,
            Arc::new(AlwaysAllowGate),
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        let payload: String = (0..500u32)
            .map(|i| (b'a' + (i % 26) as u8) as char)
            .collect();
        client.write_all(payload.as_bytes()).await.expect("write");
        client.flush().await.expect("flush");
        let mut out = vec![0u8; payload.len()];
        tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut out))
            .await
            .expect("buffered bytes delivered")
            .expect("read");
        assert_eq!(out, payload.as_bytes());
    }

    /// The bytes of the stalled-flush tests: bigger than the kernel send and
    /// receive buffers (a few MiB at most), so a target that never reads
    /// stalls the early flush. The tests build the config struct directly, so
    /// the parse-time `maxBufferBytes` cap does not apply.
    const FLUSH_FLOOD: usize = 8 * 1024 * 1024;

    /// A node that comes up after `delay` and then accepts but never reads:
    /// the early flush of the buffered bytes stalls against it. Returns the
    /// node and the address the target listens on.
    fn holding_node(delay: Duration) -> (Node, String) {
        let port = reserved_port();
        let node = Node::with_fns(
            node_config(),
            move |_| {
                Box::pin(async move {
                    tokio::time::sleep(delay).await;
                    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                        .await
                        .expect("target comes up");
                    // Accept and hold: the target never reads, so the flush
                    // stalls once the kernel buffers fill.
                    tokio::spawn(async move {
                        let mut held = Vec::new();
                        while let Ok((stream, _peer)) = listener.accept().await {
                            held.push(stream);
                        }
                    });
                    Ok(())
                }) as BoxFuture<'static, Result<(), String>>
            },
            |_| Box::pin(async { true }) as BoxFuture<'static, bool>,
        );
        (node, format!("127.0.0.1:{port}"))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stalled_early_flush_ends_the_session_after_the_flush_timeout() {
        // The target accepts but never reads: the early flush fills the
        // kernel buffers and stalls. The flush timeout ends the session
        // instead of hanging on the write forever.
        metrics::init();
        let (node, target) = holding_node(Duration::from_millis(200));
        let mut config = trigger_config(target);
        config.max_buffer_bytes = FLUSH_FLOOD * 2;
        config.wake_timeout_seconds = 10;
        let (addr, _shared, _handle) = start_with(
            config,
            node,
            Arc::new(AlwaysAllowGate),
            Timing {
                flush_timeout: Duration::from_millis(500),
                ..timing()
            },
        )
        .await;
        let listen = addr.to_string();

        let (mut reader, mut writer) = TcpStream::connect(addr)
            .await
            .expect("connect")
            .into_split();
        // Flood the connection while the node wakes: the bytes buffer up and
        // the flush then writes them to the target that never reads.
        let flood = vec![0xABu8; FLUSH_FLOOD];
        tokio::spawn(async move {
            let _ = writer.write_all(&flood).await;
            let _ = writer.flush().await;
        });
        // The session ends when the flush budget runs out; the client sees
        // the connection close. Without the flush timeout it would hang on
        // the wedged write forever.
        let mut rest = Vec::new();
        match tokio::time::timeout(Duration::from_secs(10), reader.read_to_end(&mut rest)).await {
            Ok(_) => {} // EOF or reset: the stalled flush ended the session.
            Err(_) => panic!("the stalled early flush must end the session"),
        }
        // The session is gone: the gauge is back to zero.
        wait_until(|| gauge_zero(&listen)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_client_reset_during_the_early_flush_ends_the_session() {
        // The target never reads, so the flush stalls; the flush timeout is
        // generous, so only the client reset can end the session quickly.
        metrics::init();
        let (node, target) = holding_node(Duration::from_millis(200));
        let mut config = trigger_config(target);
        config.max_buffer_bytes = FLUSH_FLOOD * 2;
        config.wake_timeout_seconds = 10;
        let (addr, _shared, _handle) = start_with(
            config,
            node,
            Arc::new(AlwaysAllowGate),
            Timing {
                flush_timeout: Duration::from_secs(30),
                ..timing()
            },
        )
        .await;
        let listen = addr.to_string();

        // The client floods the connection and then aborts it (SO_LINGER 0):
        // the reset ends the flush. The flood and the abort run off the
        // runtime thread (a blocking socket); the session must be live before
        // the reset lands.
        let flood = vec![0xCDu8; FLUSH_FLOOD];
        let client_task = tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let mut client = std::net::TcpStream::connect(addr).expect("connect");
            client.set_nodelay(true).ok();
            client.write_all(&flood).expect("flood");
            // Past the wake: the flush has started and stalled on the target
            // that never reads. The reset now ends it.
            std::thread::sleep(Duration::from_millis(1500));
            let socket = socket2::Socket::from(client);
            socket.set_linger(Some(Duration::ZERO)).expect("linger");
            drop(socket);
        });
        // The session opened: the gauge reads one before the reset lands.
        wait_until(|| gauge_one(&listen)).await;
        client_task.await.expect("client task");
        // The reset ended the stalled flush — long before the 30 s budget.
        wait_until(|| gauge_zero(&listen)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bytes_sent_during_the_early_flush_are_forwarded_in_order() {
        // The target holds the connection (reads nothing) until signalled, so
        // the early flush stalls. The client's bytes sent during the flush
        // must not be lost: they reach the target after the early bytes, in
        // order, ahead of the bytes the pump forwards.
        let port = reserved_port();
        let early = vec![0x11u8; FLUSH_FLOOD];
        let prepend = b"sent-during-the-flush".to_vec();
        let tail = b"after-the-flush".to_vec();
        let expected: Vec<u8> = early
            .iter()
            .copied()
            .chain(prepend.iter().copied())
            .chain(tail.iter().copied())
            .collect();
        let expected_len = expected.len();
        let (start_tx, start_rx) = oneshot::channel::<()>();
        let received: Arc<StdMutex<Vec<u8>>> = Arc::new(StdMutex::new(Vec::new()));
        // The wake fn is `Fn` (it may run more than once), so it cannot move
        // the channel receiver: share an option that the one call takes.
        let start_rx = Arc::new(StdMutex::new(Some(start_rx)));
        let node = Node::with_fns(
            node_config(),
            {
                let start_rx = Arc::clone(&start_rx);
                let received = Arc::clone(&received);
                move |_| {
                    let start_rx = start_rx.lock().unwrap().take().expect("the wake runs once");
                    let received = Arc::clone(&received);
                    Box::pin(async move {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                            .await
                            .expect("target comes up");
                        tokio::spawn(async move {
                            let (stream, _peer) = listener.accept().await.expect("accept");
                            // Hold the connection until the test signs the
                            // read: until then the early flush stalls against
                            // it.
                            let _ = start_rx.await;
                            let mut stream = stream;
                            let mut buf = vec![0u8; expected_len];
                            stream.read_exact(&mut buf).await.expect("read all");
                            *received.lock().unwrap() = buf;
                        });
                        Ok(())
                    }) as BoxFuture<'static, Result<(), String>>
                }
            },
            |_| Box::pin(async { true }) as BoxFuture<'static, bool>,
        );
        let mut config = trigger_config(format!("127.0.0.1:{port}"));
        config.max_buffer_bytes = FLUSH_FLOOD * 2;
        config.wake_timeout_seconds = 10;
        let (addr, _shared, _handle) = start_with(
            config,
            node,
            Arc::new(AlwaysAllowGate),
            Timing {
                flush_timeout: Duration::from_secs(30),
                ..timing()
            },
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        // The early bytes buffer while the node wakes (the flush starts once
        // the target is up and stalls against it).
        client.write_all(&early).await.expect("early");
        client.flush().await.expect("flush early");
        // Past the wake: the flush has started and stalled. The bytes sent
        // now are read during the flush and kept for the pump.
        tokio::time::sleep(Duration::from_millis(500)).await;
        client.write_all(&prepend).await.expect("prepend");
        client.flush().await.expect("flush prepend");
        // Let the flush read the prepend bytes, then let the target read: the
        // early bytes go out first, the kept bytes after them, in order.
        tokio::time::sleep(Duration::from_millis(100)).await;
        start_tx.send(()).expect("signal the target");
        // The pump forwards these after the kept bytes.
        client.write_all(&tail).await.expect("tail");
        client.flush().await.expect("flush tail");

        let received_for_wait = Arc::clone(&received);
        tokio::time::timeout(Duration::from_secs(10), async move {
            wait_until(move || received_for_wait.lock().unwrap().len() == expected_len).await;
        })
        .await
        .expect("the target must receive every byte");
        assert_eq!(
            *received.lock().unwrap(),
            expected,
            "the early bytes, the bytes kept from the flush and the pump bytes must arrive in order"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_concurrent_clients_share_one_wake() {
        let port = reserved_port();
        let wake_calls = Arc::new(AtomicUsize::new(0));
        let node = Node::with_fns(
            node_config(),
            {
                let calls = wake_calls.clone();
                move |_| {
                    let calls = calls.clone();
                    Box::pin(async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        // Hold the wake open so the second client piles
                        // onto the same flight.
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                            .await
                            .expect("target comes up");
                        tokio::spawn(async move {
                            while let Ok((stream, _peer)) = listener.accept().await {
                                tokio::spawn(echo(stream));
                            }
                        });
                        Ok(())
                    }) as BoxFuture<'static, Result<(), String>>
                }
            },
            |_| Box::pin(async { true }) as BoxFuture<'static, bool>,
        );
        let (addr, _shared, _handle) = start(
            trigger_config(format!("127.0.0.1:{port}")),
            node,
            Arc::new(AlwaysAllowGate),
        )
        .await;

        let first = TcpStream::connect(addr).await.expect("connect 1");
        tokio::time::sleep(Duration::from_millis(20)).await;
        let second = TcpStream::connect(addr).await.expect("connect 2");
        drop((first, second));
        wait_until(|| wake_calls.load(Ordering::SeqCst) >= 1).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            wake_calls.load(Ordering::SeqCst),
            1,
            "both clients must share the single flight"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn wake_timeout_rejects_with_banner_and_closes() {
        // No target ever comes up: the session ends with the default banner
        // and a close.
        let port = reserved_port();
        let mut config = trigger_config(format!("127.0.0.1:{port}"));
        config.wake_timeout_seconds = 1;
        let (addr, _shared, _handle) = start(
            config,
            slow_ready_node(Duration::from_secs(60)),
            Arc::new(AlwaysAllowGate),
        )
        .await;
        let banner = String::from_utf8(
            read_all(&mut TcpStream::connect(addr).await.expect("connect")).await,
        )
        .expect("utf8");
        assert_eq!(
            banner,
            "wol-proxy: desktop did not become reachable within 1s\r\n"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn wake_chain_failure_writes_failed_banner() {
        let port = reserved_port();
        let node = Node::with_fns(
            node_config(),
            |_| {
                Box::pin(async { Err("magic packet refused".to_string()) })
                    as BoxFuture<'static, Result<(), String>>
            },
            |_| Box::pin(async { true }) as BoxFuture<'static, bool>,
        );
        let (addr, _shared, _handle) = start(
            trigger_config(format!("127.0.0.1:{port}")),
            node,
            Arc::new(AlwaysAllowGate),
        )
        .await;
        let banner = String::from_utf8(
            read_all(&mut TcpStream::connect(addr).await.expect("connect")).await,
        )
        .expect("utf8");
        assert_eq!(
            banner,
            "wol-proxy: failed to wake desktop: magic packet refused\r\n"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn configured_reject_banner_replaces_the_default_message() {
        let mut config = trigger_config("192.0.2.1:9".to_string());
        config.wake_timeout_seconds = 1;
        config.reject_banner = Some("nope".to_string());
        let (addr, _shared, _handle) = start(
            config,
            slow_ready_node(Duration::from_secs(60)),
            Arc::new(AlwaysAllowGate),
        )
        .await;
        let banner = String::from_utf8(
            read_all(&mut TcpStream::connect(addr).await.expect("connect")).await,
        )
        .expect("utf8");
        assert_eq!(banner, "nope\r\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn over_max_sessions_rejects_and_closing_frees_the_slot() {
        // The listener budget is one session: the first client holds the
        // slot, the second is rejected with the banner (and never reaches
        // the gate), and closing the first frees the slot for the next one.
        metrics::init();
        let target = Target::new(echo).await;
        let mut config = trigger_config(target.address());
        config.max_sessions = 1;
        let (addr, _shared, _handle) = start(
            config,
            slow_ready_node(Duration::ZERO),
            Arc::new(AlwaysAllowGate),
        )
        .await;

        // The first client holds the slot.
        let mut first = TcpStream::connect(addr).await.expect("connect");
        first.write_all(b"in").await.expect("write");
        first.flush().await.expect("flush");
        let mut out = [0u8; 2];
        first.read_exact(&mut out).await.expect("echo");
        assert_eq!(&out, b"in");

        // The second client is over the budget: rejected with the default
        // banner and counted as a rejection.
        let banner = String::from_utf8(
            read_all(&mut TcpStream::connect(addr).await.expect("connect")).await,
        )
        .expect("utf8");
        assert_eq!(
            banner,
            "the listener is at its session limit; please try again\r\n"
        );
        let listen = addr.to_string();
        assert!(
            metrics::tcp_metric_line("wol_proxy_tcp_rejected_total", &listen)
                .is_some_and(|line| line.ends_with(" 1")),
            "the rejection must be counted"
        );

        // Closing the first client frees the slot: the next client is served.
        drop(first);
        wait_until(|| gauge_zero(&listen)).await;
        let mut next = TcpStream::connect(addr).await.expect("connect");
        next.write_all(b"again").await.expect("write");
        next.flush().await.expect("flush");
        let mut out = [0u8; 5];
        tokio::time::timeout(Duration::from_secs(5), next.read_exact(&mut out))
            .await
            .expect("the freed slot serves the next client")
            .expect("echo");
        assert_eq!(&out, b"again");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn gate_rejection_writes_banner_and_never_wakes() {
        let port = reserved_port();
        let wake_calls = Arc::new(AtomicUsize::new(0));
        let node = Node::with_fns(
            node_config(),
            {
                let calls = wake_calls.clone();
                move |_| {
                    let calls = calls.clone();
                    Box::pin(async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }) as BoxFuture<'static, Result<(), String>>
                }
            },
            |_| Box::pin(async { true }) as BoxFuture<'static, bool>,
        );
        let gate = FakeGate::new();
        gate.deny_acquires(1, "cannot be verified");
        let (addr, _shared, _handle) = start(
            trigger_config(format!("127.0.0.1:{port}")),
            node,
            Arc::new(gate),
        )
        .await;
        let banner = String::from_utf8(
            read_all(&mut TcpStream::connect(addr).await.expect("connect")).await,
        )
        .expect("utf8");
        assert_eq!(banner, "cannot be verified\r\n");
        assert_eq!(wake_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_unavailable_gate_tells_the_client_to_try_again() {
        // The one acquire hangs: the gate timeout turns it into
        // `Unavailable`, whose banner hints at a retry (a `Denied` reason
        // passes through verbatim instead).
        let port = reserved_port();
        let gate = FakeGate::new();
        gate.hang_acquires(1);
        let (addr, _shared, _handle) = start_with(
            trigger_config(format!("127.0.0.1:{port}")),
            slow_ready_node(Duration::from_secs(60)),
            Arc::new(gate),
            Timing {
                gate_timeout: Duration::from_millis(100),
                ..timing()
            },
        )
        .await;
        let banner = String::from_utf8(
            read_all(&mut TcpStream::connect(addr).await.expect("connect")).await,
        )
        .expect("utf8");
        assert_eq!(
            banner,
            "the gate acquire call timed out; please try again\r\n"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stuck_gate_mutex_does_not_stall_a_new_client_forever() {
        // Every gate call of a listener is serialised behind `gate_mutex`, so
        // one stuck call (or a backlog of queued ones) keeps the mutex busy.
        // Without an overall budget a new client's wait for the mutex would
        // stall for the whole hold. With the overall budget (two gate
        // timeouts) the new client's wait ends with the `Unavailable` banner
        // (a retry hint) instead — the listener answers new clients with a
        // clear verdict while the gate is stuck, rather than hanging them.
        //
        // The test holds the mutex itself: the listener's own callers release
        // it at the gate timeout, so only an outside hold can outlast the
        // overall budget and stand in for a stuck gate call.
        let (addr, shared, handle) = start_with(
            trigger_config(format!("127.0.0.1:{}", reserved_port())),
            slow_ready_node(Duration::ZERO),
            Arc::new(FakeGate::new()),
            Timing {
                gate_timeout: Duration::from_millis(150),
                ..timing()
            },
        )
        .await;

        // A stuck gate call (simulated): the mutex stays held well past the
        // new client's overall budget of 2 × 150 ms.
        let held = shared.gate_mutex.lock().await;

        // A new client connects while the mutex is stuck. Its acquire waits
        // for the mutex; the overall budget ends the wait and it gets the
        // `Unavailable` banner. `read_all` has a 10 s budget, so a stall
        // would fail the test rather than hang it.
        let banner = String::from_utf8(
            read_all(&mut TcpStream::connect(addr).await.expect("connect")).await,
        )
        .expect("utf8");
        assert_eq!(
            banner,
            "the gate acquire call did not complete; the gate is busy; please try again\r\n"
        );

        drop(held);
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_watcher_reconciles_the_gate_with_the_live_claim_count() {
        let target = Target::new(echo).await;
        let gate = Arc::new(FakeGate::new());
        let (addr, _shared, handle) = start_with(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
            Timing {
                reconcile_interval: Duration::from_millis(20),
                ..timing()
            },
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"hello").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 5];
        client.read_exact(&mut out).await.expect("echo");
        // Keep the session alive past a reconcile interval so the watcher
        // observes the live claim count (the session holds its claim).
        tokio::time::sleep(Duration::from_millis(60)).await;
        wait_until(|| {
            gate.reconciles()
                .iter()
                .any(|(node, live)| node == "desktop" && *live == 1)
        })
        .await;
        drop(client);
        // The session ended and its claim was released: the next reconcile
        // reports zero live claims.
        wait_until(|| {
            gate.reconciles()
                .iter()
                .any(|(node, live)| node == "desktop" && *live == 0)
        })
        .await;
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_reconcile_does_not_count_an_idle_released_session() {
        // The session idle-releases its claim but stays connected: the gate
        // holds nothing for it any more, so the reconcile must report zero —
        // a session count would keep reporting one for the open connection.
        let target = Target::new(echo).await;
        let gate = Arc::new(FakeGate::new());
        let (addr, _shared, handle) = start_with(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
            Timing {
                reconcile_interval: Duration::from_millis(20),
                ..timing()
            },
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"hello").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 5];
        client.read_exact(&mut out).await.expect("echo");
        // The session holds its claim: the reconcile must see one before the
        // idle release (otherwise a zero below could be a vacuous early one).
        wait_until(|| {
            gate.reconciles()
                .iter()
                .any(|(node, live)| node == "desktop" && *live == 1)
        })
        .await;
        // The watcher idle-releases the claim; the connection stays open.
        wait_until(|| gate.releases() >= 1).await;
        // The next reconcile must report zero live claims — the session is
        // still connected but holds nothing.
        wait_until(|| {
            gate.reconciles()
                .iter()
                .any(|(node, live)| node == "desktop" && *live == 0)
        })
        .await;
        drop(client);
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_reconcile_counts_a_claim_still_queued_for_release() {
        // The client disconnects while the gate's release hangs: the timed-out
        // release falls to the retry queue and the session leaves the table.
        // The gate still holds the claim (the queued worker has not released
        // it), so the reconcile must count one — a session count would report
        // zero and let the gate drop the interlock entry.
        let target = Target::new(echo).await;
        let gate = Arc::new(FakeGate::new());
        // Every release attempt hangs: the queued worker never finishes it
        // within the test, so the claim stays queued.
        gate.hang_releases(1000);
        let (addr, shared, handle) = start_with(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
            Timing {
                // The release attempt dies at the gate timeout (200 ms) and
                // the retry worker keeps re-offering the claim; the session
                // never idle-releases (only the disconnect releases it).
                idle_timeout: Duration::from_secs(3600),
                gate_timeout: Duration::from_millis(200),
                reconcile_interval: Duration::from_millis(20),
                ..timing()
            },
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"queued").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 6];
        client.read_exact(&mut out).await.expect("echo");
        // The disconnect ends the session: the normal-close release hangs at
        // the gate, times out and the `PendingRelease` guard queues the
        // claim. Wait for the settled state — the session is out of the table
        // but the claim is still queued — before counting the records: the
        // connected session already recorded a one, and during the hang the
        // session is still (unheld) in the table.
        drop(client);
        wait_until(|| shared.release.pending() == 1 && shared.table.snapshot().is_empty()).await;
        let before = gate.reconciles().len();
        // From here on the session is gone and only the queued claim keeps
        // the gate busy: the reconcile must count it.
        wait_until(|| {
            gate.reconciles()[before..]
                .iter()
                .any(|(node, live)| node == "desktop" && *live == 1)
        })
        .await;
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_reconcile_counts_a_claim_whose_release_is_in_flight() {
        // A claim whose release is in flight (taken out of the session, not
        // yet released, queued or confirmed) must still be counted: the gate
        // holds it until the release completes. A second session's acquire
        // parks on the gate mutex so the watcher's reconcile queues behind
        // the in-flight release; when the mutex frees, the reconcile counts
        // the in-flight claim (via the `releasing` count) together with the
        // newly granted one. A held-only count would report one and let the
        // gate drop the interlock entry of a claim it still holds.
        let target = Target::new(echo).await;
        let gate = Arc::new(FakeGate::new());
        let (addr, shared, handle) = start_with(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
            Timing {
                reconcile_interval: Duration::from_millis(20),
                ..timing()
            },
        )
        .await;

        let mut client_a = TcpStream::connect(addr).await.expect("connect A");
        client_a.write_all(b"hello").await.expect("write A");
        client_a.flush().await.expect("flush A");
        let mut out = [0u8; 5];
        client_a.read_exact(&mut out).await.expect("echo A");
        // Session A holds its claim: a one before the steer.
        wait_until(|| {
            gate.reconciles()
                .iter()
                .any(|(node, live)| node == "desktop" && *live == 1)
        })
        .await;

        // Park the next acquire: session B's grant holds the gate mutex, so
        // the watcher's reconcile queues behind it.
        gate.park_acquires(1);
        let mut client_b = TcpStream::connect(addr).await.expect("connect B");
        client_b.write_all(b"world").await.expect("write B");
        client_b.flush().await.expect("flush B");
        wait_until(|| gate.parked_acquires() >= 1).await;
        // Let the watcher fire a reconcile and queue it behind the parked
        // acquire (it cannot record while the mutex is held).
        tokio::time::sleep(Duration::from_millis(100)).await;

        // The disconnect ends session A: its release takes the claim and
        // queues behind the parked acquire — the claim is now in flight
        // (releasing), held by neither the session nor the queue.
        drop(client_a);
        wait_until(|| shared.releasing.load(Ordering::SeqCst) == 1).await;

        // The parked acquire completes: the claim enters session B under the
        // gate mutex, the mutex frees and the waiting reconcile runs first
        // (the release queues behind it). It must count both claims.
        gate.unhang_acquires();
        wait_until(|| {
            gate.reconciles()
                .iter()
                .any(|(node, live)| node == "desktop" && *live == 2)
        })
        .await;
        drop(client_b);
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_reconcile_counts_a_claim_granted_while_a_reconcile_waited() {
        // The first acquire parks on the gate mutex: the watcher's reconcile
        // queues behind it. The claim enters the session before the mutex
        // drops, so the waiting reconcile — which counts under the mutex —
        // sees the session as a holder. A count computed before the mutex
        // would miss the claim and report zero while the gate holds one.
        let target = Target::new(echo).await;
        let gate = Arc::new(FakeGate::new());
        let (addr, _shared, handle) = start_with(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
            Timing {
                reconcile_interval: Duration::from_millis(20),
                ..timing()
            },
        )
        .await;

        gate.park_acquires(1);
        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"hello").await.expect("write");
        client.flush().await.expect("flush");
        wait_until(|| gate.parked_acquires() >= 1).await;
        // Let the watcher fire a reconcile and queue it behind the parked
        // acquire (it cannot record while the mutex is held).
        tokio::time::sleep(Duration::from_millis(100)).await;
        let before = gate.reconciles().len();

        // The parked acquire completes: the claim is stored under the gate
        // mutex, the mutex frees and the waiting reconcile runs. Its record
        // is the first after the snapshot and must count the claim.
        gate.unhang_acquires();
        let mut out = [0u8; 5];
        client.read_exact(&mut out).await.expect("echo");
        wait_until(|| gate.reconciles().len() > before).await;
        assert_eq!(
            gate.reconciles()[before].1, 1,
            "the reconcile that waited for the gate mutex must count the claim granted while it waited"
        );
        drop(client);
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_hung_acquire_does_not_stall_the_idle_release_of_another_session() {
        // Session A re-acquires through a gate that hangs: its `op` lock is
        // busy for the whole gate timeout. The watcher takes the `op` lock
        // with `try_lock` and skips A, so session B — idle past the timeout —
        // is still released on schedule. A watcher that waited for the lock
        // would serialize behind A and delay B's release by the full gate
        // timeout.
        let target = Target::new(echo).await;
        let gate = Arc::new(FakeGate::new());
        let (addr, _shared, handle) = start_with(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
            Timing {
                gate_timeout: Duration::from_secs(2),
                ..timing()
            },
        )
        .await;

        let mut client_a = TcpStream::connect(addr).await.expect("connect A");
        let mut client_b = TcpStream::connect(addr).await.expect("connect B");
        // Both sessions acquire and then idle-release (the watcher's first
        // pass); neither holds a claim any more.
        wait_until(|| gate.releases() >= 2).await;
        // The next acquire hangs: only the gate timeout ends it. A's byte
        // is the only pending acquire, so A consumes the hang and parks —
        // the test waits for that before steering B.
        gate.hang_acquires(1);
        client_a.write_all(b"a").await.expect("write a");
        client_a.flush().await.expect("flush a");
        wait_until(|| gate.hung_acquires() == 1).await;
        // B re-acquires through the same gate (the hang is consumed) and
        // its byte is echoed.
        client_b.write_all(b"b").await.expect("write b");
        client_b.flush().await.expect("flush b");
        let mut out = [0u8; 1];
        client_b.read_exact(&mut out).await.expect("echo b");
        // B goes idle again: its release must land while A is still hung.
        tokio::time::timeout(Duration::from_secs(1), wait_until(|| gate.releases() >= 3))
            .await
            .expect("B's idle release must not wait for A's hung acquire");
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_waking_session_is_exempt_from_the_idle_release() {
        // The target is down for 3 s — three times the 1 s idle timeout.
        // The session is still connecting, so the watcher must not release
        // its claim; the buffered bytes are then forwarded with the held
        // claim (no re-acquire, no release).
        let port = reserved_port();
        let node = Node::with_fns(
            node_config(),
            move |_| {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                        .await
                        .expect("target comes up");
                    tokio::spawn(async move {
                        while let Ok((stream, _peer)) = listener.accept().await {
                            tokio::spawn(echo(stream));
                        }
                    });
                    Ok(())
                }) as BoxFuture<'static, Result<(), String>>
            },
            |_| Box::pin(async { true }) as BoxFuture<'static, bool>,
        );
        let gate = Arc::new(FakeGate::new());
        let mut config = trigger_config(format!("127.0.0.1:{port}"));
        config.wake_timeout_seconds = 10;
        let (addr, _shared, handle) = start_with(
            config,
            node,
            gate.clone(),
            Timing {
                idle_timeout: Duration::from_secs(1),
                ..timing()
            },
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"wake me").await.expect("write");
        client.flush().await.expect("flush");
        // Past the idle timeout while the wake is still running: the claim
        // must still be held.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            gate.releases(),
            0,
            "the connecting session must not idle-release"
        );
        let mut out = vec![0u8; 7];
        tokio::time::timeout(Duration::from_secs(10), client.read_exact(&mut out))
            .await
            .expect("buffered bytes delivered after the wake")
            .expect("read");
        assert_eq!(&out, b"wake me");
        // The bytes were forwarded with the held claim: no re-acquire and
        // no release happened.
        assert_eq!(gate.acquires(), 1);
        assert_eq!(gate.releases(), 0);
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn client_half_close_delivers_the_remaining_reply() {
        // Port of test_client_half_close_still_delivers_the_remaining_reply
        // from test_ssh_sessions.py: the target greets first (like an sshd
        // banner) so the client knows the pipe is established before it
        // half-closes; the target then reads to the client's EOF and answers
        // with the data it received.
        let target = Target::new(|mut stream| async move {
            let _ = stream.write_all(b"hello\n").await;
            let _ = stream.flush().await;
            let mut buf = vec![0u8; 4096];
            let mut data = Vec::new();
            while let Ok(n) = stream.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
            }
            let _ = stream.write_all(b"reply:").await;
            let _ = stream.write_all(&data).await;
            let _ = stream.flush().await;
        })
        .await;
        let (addr, _shared, _handle) = start(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            Arc::new(AlwaysAllowGate),
        )
        .await;

        // Owned halves: shutting down only the write half mirrors Python's
        // `write_eof()` (tokio's `TcpStream::shutdown` closes both ways).
        let (mut reader, mut writer) = TcpStream::connect(addr)
            .await
            .expect("connect")
            .into_split();
        // Read the greeting first: it arrives through the pipe, so the
        // half-close below is handled in the pipe phase, not the connect one.
        let mut greeting = [0u8; 6];
        reader.read_exact(&mut greeting).await.expect("greeting");
        assert_eq!(&greeting, b"hello\n");
        writer.write_all(b"request").await.expect("write");
        writer.flush().await.expect("flush");
        writer.shutdown().await.expect("half-close");
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), reader.read_to_end(&mut out))
            .await
            .expect("read to end")
            .expect("read");
        assert_eq!(out, b"reply:request");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn target_half_close_reaches_the_client() {
        // The target writes, half-closes; the client must see the reply and
        // the EOF (the opposite direction stays open until the client goes).
        let target = Target::new(|mut stream| async move {
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n > 0 {
                let _ = stream.write_all(b"pong:").await;
                let _ = stream.write_all(&buf[..n]).await;
                let _ = stream.flush().await;
            }
            let _ = stream.shutdown().await;
        })
        .await;
        let (addr, _shared, _handle) = start(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            Arc::new(AlwaysAllowGate),
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"ping").await.expect("write");
        client.flush().await.expect("flush");
        let out = read_all(&mut client).await;
        assert_eq!(out, b"pong:ping");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn upstream_reset_ends_the_session() {
        // The target accepts, lets the client bytes arrive unread and then
        // closes with them unread: the connection resets and the session
        // must end without hanging (test_ssh_sessions.py aborts the
        // upstream transport the same way).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((stream, _peer)) = listener.accept().await {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    drop(stream); // unread data: close sends a reset
                });
            }
        });
        let gate = Arc::new(FakeGate::new());
        let (listen, _shared, _handle) = start(
            trigger_config(addr.to_string()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
        )
        .await;

        let mut client = TcpStream::connect(listen).await.expect("connect");
        client.write_all(b"x").await.expect("write");
        client.flush().await.expect("flush");
        // The reset surfaces as a read error or EOF; either ends the read.
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut out)).await;
        // The reset ends the session; the RAII guard releases the claim.
        wait_until(|| gate.releases() >= 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn idle_session_releases_the_claim_and_reacquires_on_the_next_byte() {
        let target = Target::new(echo).await;
        let gate = Arc::new(FakeGate::new());
        let (addr, _shared, _handle) = start(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"a").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 1];
        client.read_exact(&mut out).await.expect("echo a");
        // The idle watcher releases the claim after the injected idle
        // timeout; the connection stays open.
        wait_until(|| gate.releases() >= 1).await;
        assert_eq!(gate.acquires(), 1);
        // The next byte re-acquires before it is forwarded.
        client.write_all(b"b").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 1];
        client.read_exact(&mut out).await.expect("echo b");
        assert_eq!(gate.acquires(), 2);
        assert_eq!(gate.releases(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn failed_reacquire_after_idle_closes_the_session() {
        let target = Target::new(echo).await;
        let gate = Arc::new(FakeGate::new());
        let (addr, _shared, _handle) = start(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"a").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 1];
        client.read_exact(&mut out).await.expect("echo a");
        wait_until(|| gate.releases() >= 1).await;
        // The idle release freed the claim; a denying gate ends the
        // session on the next byte without forwarding it.
        gate.deny_acquires(1, "cannot be verified");
        client.write_all(b"b").await.expect("write");
        client.flush().await.expect("flush");
        let out = read_all(&mut client).await;
        assert!(out.is_empty(), "the closed session must not echo: {out:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_target_push_after_the_idle_release_reacquires_before_delivery() {
        // The target-initiated direction (the client stays silent): the
        // session idles past the timeout and the claim is released, then the
        // target pushes a byte on its own. The target->client pump must
        // re-acquire a claim before it delivers the byte — a forwarded byte
        // without a claim would let the coordinator suspend a node mid
        // session. The re-acquire shares the pump's forward path with the
        // client-initiated direction (the byte is forwarded under a claim,
        // or the session ends without forwarding it).
        let target = Target::new(|mut stream: TcpStream| {
            Box::pin(async move {
                // Push only after the idle release (50 ms timeout plus the
                // check interval): the session holds no claim any more.
                tokio::time::sleep(Duration::from_millis(120)).await;
                let _ = stream.write_all(b"push").await;
                let _ = stream.flush().await;
                echo(stream).await;
            }) as BoxFuture<'static, ()>
        })
        .await;
        let gate = Arc::new(FakeGate::new());
        let (addr, _shared, _handle) = start(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
        )
        .await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        // The session acquires its claim and stays silent: the watcher
        // releases the claim while the client sends nothing.
        wait_until(|| gate.releases() >= 1).await;
        assert_eq!(gate.acquires(), 1);
        // The target's push arrives after the release: the pump re-acquires
        // before delivering it.
        let mut out = [0u8; 4];
        client.read_exact(&mut out).await.expect("the pushed bytes");
        assert_eq!(&out, b"push");
        assert_eq!(gate.acquires(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aborting_the_listener_task_cascades_to_the_session_tasks() {
        // The hard stop aborts the listener task; the session handles and
        // the watcher are abort-on-drop, so the abort cascades: the stuck
        // session's keeper queues its claim and the client sees the
        // connection close. Without the cascade the session task (and its
        // sockets) would outlive the listener.
        metrics::init();
        let target = Target::new(echo).await;
        let gate = FakeGate::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let listen = addr.to_string();
        let mut config = trigger_config(target.address());
        config.listen = listen.clone();
        let shared = Shared::new(
            config,
            slow_ready_node(Duration::ZERO),
            Arc::new(InMemoryActivity::new()),
            Arc::new(gate.clone()),
        );
        let shared_for_test = shared.clone();
        // The sender stays alive (unused): dropping it would resolve the
        // shutdown and let the graceful drain run instead of the hard stop.
        let (_stop_tx, stop_rx) = oneshot::channel::<()>();
        let shutdown = Box::pin(async move {
            let _ = stop_rx.await;
        });
        let handle =
            tokio::spawn(
                async move { run_listener(listener, shared, Duration::ZERO, shutdown).await },
            );

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"stuck").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 5];
        client.read_exact(&mut out).await.expect("echo");
        // The session is live: the gauge reads one before the hard stop.
        wait_until(|| gauge_one(&listen)).await;
        // The hard stop: abort the listener task (what main does past the
        // grace period) while the shutdown is still pending — the graceful
        // drain never runs, so only the abort-on-drop handles can end the
        // session. (Dropping the sender instead would resolve the shutdown
        // and race the graceful drain path.)
        handle.abort();
        let _ = handle.await;
        // The cascade ended the session: the keeper queued the claim (the
        // detached retry worker releases it) and the gauge is back to zero.
        wait_until(|| gate.releases() >= 1).await;
        wait_until(|| gauge_zero(&listen)).await;
        assert_eq!(shared_for_test.release.pending(), 0);
        // The client sees the connection close: the aborted session's
        // sockets went with it.
        let mut rest = Vec::new();
        match tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut rest)).await {
            Ok(_) => {} // EOF or reset: the session sockets are gone.
            Err(_) => panic!("the hard stop must close the client connection"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn buffer_limit_applies_backpressure_without_dropping_data() {
        // The target is down and the client sends far more than
        // maxBufferBytes: the read stops at the limit (TCP backpressure,
        // nothing dropped) and everything arrives in order once the target
        // is up.
        let port = reserved_port();
        let node = Node::with_fns(
            node_config(),
            move |_| {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                        .await
                        .expect("target comes up");
                    tokio::spawn(async move {
                        while let Ok((stream, _peer)) = listener.accept().await {
                            tokio::spawn(echo(stream));
                        }
                    });
                    Ok(())
                }) as BoxFuture<'static, Result<(), String>>
            },
            |_| Box::pin(async { true }) as BoxFuture<'static, bool>,
        );
        let mut config = trigger_config(format!("127.0.0.1:{port}"));
        config.max_buffer_bytes = 4096;
        config.wake_timeout_seconds = 5;
        let (addr, _shared, _handle) = start(config, node, Arc::new(AlwaysAllowGate)).await;

        let payload: Vec<u8> = (0..65536u32).map(|i| (i % 251) as u8).collect();
        // Owned halves: the writer moves into the task that floods the
        // connection while the reader stays here.
        let (mut reader, mut writer) = TcpStream::connect(addr)
            .await
            .expect("connect")
            .into_split();
        let flood = payload.clone();
        tokio::spawn(async move {
            let _ = writer.write_all(&flood).await;
            let _ = writer.flush().await;
        });
        let mut out = vec![0u8; payload.len()];
        tokio::time::timeout(Duration::from_secs(5), reader.read_exact(&mut out))
            .await
            .expect("all bytes delivered in order")
            .expect("read");
        assert_eq!(out, payload, "no data may be dropped");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn client_abort_ends_the_session_and_closes_the_gauge() {
        metrics::init();
        let target = Target::new(echo).await;
        let gate = Arc::new(FakeGate::new());
        let (addr, _shared, _handle) = start(
            trigger_config(target.address()),
            slow_ready_node(Duration::ZERO),
            gate.clone(),
        )
        .await;
        let listen = addr.to_string();

        // Abort the client mid-session: the RAII guard releases the claim
        // and drops the session gauge back to zero.
        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"abort me").await.expect("write");
        client.flush().await.expect("flush");
        drop(client);
        wait_until(|| gate.releases() >= 1).await;
        assert_eq!(gate.acquires(), 1);
        wait_until(|| gauge_zero(&listen)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cancelled_release_is_not_lost_the_retry_queue_completes_it() {
        // The release hangs at the gate while the task awaiting it is
        // cancelled (hard stop): the pending guard must hand the claim to
        // the retry queue instead of losing it, and the queue must release
        // it exactly once.
        let gate = FakeGate::new();
        gate.hang_releases(1);
        let shared = Shared::new(
            trigger_config("192.0.2.1:22".to_string()),
            slow_ready_node(Duration::ZERO),
            Arc::new(InMemoryActivity::new()),
            Arc::new(gate.clone()),
        );
        *shared.timing.lock().unwrap() = timing();
        let session = Arc::new(Session::new(shared, "127.0.0.1:1".to_string()));
        session.ensure_claim().await.expect("acquire");
        let releasing = {
            let session = Arc::clone(&session);
            tokio::spawn(async move { session.release_claim().await })
        };
        // The release is in flight at the hung gate; now cancel the waiter.
        wait_until(|| gate.hung_releases() == 1).await;
        releasing.abort();
        let _ = releasing.await;
        // The guard queued the claim: the retry worker releases it once
        // (the hung attempt is the first, the successful retry the second).
        wait_until(|| gate.releases() >= 1).await;
        assert_eq!(
            gate.releases(),
            1,
            "the claim must be released exactly once"
        );
        assert_eq!(gate.release_attempts(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_denied_release_is_dropped_and_not_re_queued() {
        // A `Denied` verdict is a policy decision: the release is dropped,
        // not handed to the retry queue (a retry would not change the
        // outcome — the next reconcile heals the gate's durable state). The
        // retry worker would attempt the queued claim again within its
        // initial backoff, so a single attempt after a generous wait proves
        // the claim was dropped instead of re-queued.
        let gate = FakeGate::new();
        gate.deny_releases(1);
        let shared = Shared::new(
            trigger_config("192.0.2.1:22".to_string()),
            slow_ready_node(Duration::ZERO),
            Arc::new(InMemoryActivity::new()),
            Arc::new(gate.clone()),
        );
        *shared.timing.lock().unwrap() = timing();
        let session = Arc::new(Session::new(shared.clone(), "127.0.0.1:1".to_string()));
        session.ensure_claim().await.expect("acquire");
        session.release_claim().await;
        // The single attempt is the denial itself: no retry follows.
        assert_eq!(gate.release_attempts(), 1);
        // Give a re-queued claim ample time to be retried (the retry worker's
        // initial backoff is 50 ms); the attempt count must stay at one.
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(5)).await;
            if gate.release_attempts() > 1 {
                break;
            }
        }
        assert_eq!(
            gate.release_attempts(),
            1,
            "a denied release must be dropped, not re-queued"
        );
        assert_eq!(shared.release.pending(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn graceful_drain_cancels_running_sessions_and_releases_once() {
        // Shutdown stops accepting; the drain (zero here) ends the running
        // sessions, whose RAII guards release the claim exactly once.
        metrics::init();
        let target = Target::new(echo).await;
        let gate = Arc::new(FakeGate::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut config = trigger_config(target.address());
        config.listen = addr.to_string();
        let shared = Shared::new(
            config,
            slow_ready_node(Duration::ZERO),
            Arc::new(InMemoryActivity::new()),
            gate.clone(),
        );
        *shared.timing.lock().unwrap() = timing();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        // Boxed: `run_listener` re-polls the shutdown future, so it must be
        // `Unpin` (a plain async block is not).
        let shutdown = Box::pin(async move {
            let _ = stop_rx.await;
        });
        let handle =
            tokio::spawn(
                async move { run_listener(listener, shared, Duration::ZERO, shutdown).await },
            );

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"drain me").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 8];
        client.read_exact(&mut out).await.expect("echo");
        // The session is up; shut the listener down and let it drain.
        stop_tx.send(()).expect("signal");
        handle.await.expect("listener task").expect("clean outcome");
        // The cancelled session cannot await its release: the keeper handed
        // the claim to the retry queue, which releases it.
        wait_until(|| gate.releases() >= 1).await;
        assert_eq!(gate.acquires(), 1);
        assert!(gauge_zero(&addr.to_string()));
        // The listener reconciled the gate once at shutdown, with the final
        // live count (zero: the session is gone).
        assert!(gate.reconciles().contains(&(String::from("desktop"), 0)));
        // The cancelled session must not leave detached pumps behind: the
        // client sees the connection end (EOF or reset), and bytes it sends
        // afterwards can never re-acquire a claim (acquires stays 1).
        let mut rest = Vec::new();
        match tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut rest)).await {
            Ok(_result) => {} // EOF or reset: the session sockets are gone.
            Err(_) => panic!("the cancelled session must close the client connection"),
        }
        let _ = client.write_all(b"more bytes after the drain").await;
        let _ = client.flush().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            gate.acquires(),
            1,
            "no pump may outlive the cancelled session and re-acquire"
        );
    }

    /// The timing of the shutdown-queue tests: the gate timeout stays short
    /// so a stuck release cannot wedge the listener shutdown for long; the
    /// session never idles (the claim survives until the drain cancels it)
    /// and the periodic reconcile never fires (only the final one runs).
    fn shutdown_timing() -> Timing {
        Timing {
            idle_timeout: Duration::from_secs(3600),
            gate_timeout: Duration::from_millis(300),
            reconcile_interval: Duration::from_secs(3600),
            ..timing()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_shutdown_waits_for_the_release_queue_but_not_forever() {
        // The session is cancelled by the drain while its release hangs at
        // the gate: the keeper hands the claim to the retry queue, whose
        // worker cannot finish it. The listener's shutdown must bound its
        // wait (the gate timeout), not drop the claim (the detached worker
        // keeps it, reported by the depth gauge) and not hang forever.
        metrics::init();
        let target = Target::new(echo).await;
        let gate = FakeGate::new();
        // Every release attempt hangs: the worker cannot finish within the
        // test (it is bounded by the retry deadline, not by the shutdown).
        gate.hang_releases(1000);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let listen = addr.to_string();
        let mut config = trigger_config(target.address());
        config.listen = listen.clone();
        let shared = Shared::new(
            config,
            slow_ready_node(Duration::ZERO),
            Arc::new(InMemoryActivity::new()),
            Arc::new(gate.clone()),
        );
        *shared.timing.lock().unwrap() = shutdown_timing();
        let shared_for_test = shared.clone();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let shutdown = Box::pin(async move {
            let _ = stop_rx.await;
        });
        let handle =
            tokio::spawn(
                async move { run_listener(listener, shared, Duration::ZERO, shutdown).await },
            );

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"stuck").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 5];
        client.read_exact(&mut out).await.expect("echo");
        // The drain cancels the session: the keeper queues the claim and the
        // worker's release hangs. The shutdown wait is bounded by the gate
        // timeout (300 ms here) and then ends; the listener completes.
        stop_tx.send(()).expect("signal");
        handle.await.expect("listener task").expect("clean outcome");
        // The claim was not dropped by the shutdown: the detached worker
        // still holds it and the depth gauge reports the queue.
        assert_eq!(shared_for_test.release.pending(), 1);
        assert_eq!(
            metrics::tcp_metric_line("wol_proxy_tcp_release_queue_depth", &listen),
            Some(format!(
                "wol_proxy_tcp_release_queue_depth{{listen=\"{listen}\"}} 1"
            ))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn wait_shutdown_completes_once_the_broadcast_fires() {
        // The shutdown adapter is a plain `()` future that finishes with the
        // broadcast: it must not complete before the send and must complete
        // right after it.
        let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
        let mut wait = wait_shutdown(rx);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut wait)
                .await
                .is_err(),
            "the future must not complete before the signal"
        );
        tx.send(()).expect("send");
        tokio::time::timeout(Duration::from_secs(5), &mut wait)
            .await
            .expect("the signal completes the future");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn forwarded_bytes_touch_the_activity_tracker() {
        // Every forwarded byte counts as node activity (test_ssh_activity.py):
        // the open session shows up as an active request and a recent
        // last-activity timestamp.
        let target = Target::new(echo).await;
        let activity = Arc::new(InMemoryActivity::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut config = trigger_config(target.address());
        config.listen = addr.to_string();
        let shared = Shared::new(
            config,
            slow_ready_node(Duration::ZERO),
            activity.clone(),
            Arc::new(AlwaysAllowGate),
        );
        *shared.timing.lock().unwrap() = timing();
        let handle = tokio::spawn(async move {
            run_listener(listener, shared, Duration::from_secs(60), future::pending()).await
        });

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"keepalive").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 9];
        client.read_exact(&mut out).await.expect("echo");
        assert!(activity.last_activity("desktop").is_some());
        assert_eq!(activity.active_requests("desktop"), 1);
        assert!(activity.last_activity("desktop").is_some());
        drop(client);
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn first_connection_drives_the_node_to_ready() {
        // The first connection runs the wake flow; the node ends Ready.
        let port = reserved_port();
        let node = Node::with_fns(
            node_config(),
            move |_| {
                Box::pin(async move {
                    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                        .await
                        .expect("target comes up");
                    tokio::spawn(async move {
                        while let Ok((stream, _peer)) = listener.accept().await {
                            tokio::spawn(echo(stream));
                        }
                    });
                    Ok(())
                }) as BoxFuture<'static, Result<(), String>>
            },
            |_| Box::pin(async { true }) as BoxFuture<'static, bool>,
        );
        let (addr, _shared, _handle) = start(
            trigger_config(format!("127.0.0.1:{port}")),
            node.clone(),
            Arc::new(AlwaysAllowGate),
        )
        .await;
        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.write_all(b"x").await.expect("write");
        client.flush().await.expect("flush");
        let mut out = [0u8; 1];
        client.read_exact(&mut out).await.expect("echo");
        assert_eq!(node.phase(), Phase::Ready);
    }
}
