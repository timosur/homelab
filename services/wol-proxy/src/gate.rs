//! Session claims: the gate a trigger session must pass before it is served.
//!
//! Every accepted TCP session acquires a claim through a [`SessionGate`] so
//! the power coordinator (stage 4) never suspends a node with an active
//! session. Stage 3 ships [`AlwaysAllowGate`]; stage 4 implements the same
//! trait on top of the Kubernetes interlock (a ConfigMap `ssh_active`
//! counter updated with optimistic compare-and-set), whose API calls are
//! async and can fail, conflict or be unreachable.
//!
//! Releasing is async and fallible, so:
//! - the normal-close and idle-release paths *await* [`SessionGate::release`]
//!   (bounded by the gate timeout);
//! - a failing release — or a release whose awaiting task was cancelled
//!   (mid-release included) — falls back to [`ReleaseQueue`]: a
//!   gate-owned retry queue whose per-claim workers retry with backoff
//!   until the release succeeds, the gate denies it (a policy decision: the
//!   claim is dropped and the periodic reconcile heals the durable state) or
//!   the retry deadline passes, so cancellation never loses a release and no
//!   claim is retried forever.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::future::BoxFuture;

use crate::metrics::TcpMetricsHandle;

/// An acquired session claim. Stage 4 will carry the interlock ownership
/// token; stage 3 treats it as opaque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionClaim {
    id: String,
    /// Process-unique serial: no two claim instances ever share it, even
    /// when their ids match — a retried release is always recognisable as
    /// the same claim, so the gate can treat releases idempotently per
    /// claim.
    serial: u64,
}

/// Source of the claim serials: process-wide and monotonic.
static CLAIM_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl SessionClaim {
    pub fn new(id: impl Into<String>) -> SessionClaim {
        SessionClaim {
            id: id.into(),
            serial: CLAIM_SERIAL.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The process-unique serial of this claim instance.
    pub fn serial(&self) -> u64 {
        self.serial
    }
}

/// Why a gate call failed:
/// - [`Denied`](GateError::Denied) is a policy decision (the claim limit is
///   reached, a suspend is in progress): the client sees the reason; a retry
///   would not change the outcome.
/// - [`Unavailable`](GateError::Unavailable) is transient (the gate could
///   not be reached or a call timed out): the client is told to try again.
// Stage 3 only matches `Denied` (the banner path); the stage-4 interlock
// gate constructs it. The test gate constructs it under `cfg(test)`.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateError {
    Denied(String),
    Unavailable(String),
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GateError::Denied(reason) => write!(f, "denied: {reason}"),
            GateError::Unavailable(reason) => write!(f, "unavailable: {reason}"),
        }
    }
}

impl std::error::Error for GateError {}

/// The claim protocol one trigger session must pass. All calls are async and
/// fallible: the stage-4 Kubernetes interlock updates a ConfigMap counter
/// with optimistic compare-and-set and can conflict or be unreachable.
///
/// The caller serialises every gate call of one listener behind a single
/// mutex (the gate sees one call at a time), held only around the individual
/// call and never across a backoff sleep. That serialisation is a deliberate
/// throughput limit: a slow gate call delays the calls queued behind it, so
/// every caller bounds its whole lock+call by an overall budget (two gate
/// timeouts) and treats an elapsed budget as `Unavailable` rather than
/// stalling indefinitely. Implementations should keep calls fast; a gate that
/// is routinely slower than the budget turns into widespread `Unavailable`
/// verdicts.
pub trait SessionGate: Send + Sync + 'static {
    /// Claim a session for `node`. [`GateError::Denied`] rejects the
    /// connection (banner + close); [`GateError::Unavailable`] tells the
    /// client to try again.
    fn acquire(&self, node: &str) -> BoxFuture<'static, Result<SessionClaim, GateError>>;
    /// Release a claim: the session ended or went idle. The claim is moved
    /// in so a failed release can be retried with the same token. The call
    /// may repeat for the same claim (the retry queue re-offers it after a
    /// failure or a timeout), so implementations must be idempotent per
    /// claim: releasing an already-released claim must succeed, not fail.
    /// Every claim carries a process-unique serial ([`SessionClaim::serial`])
    /// so a repeated call is always recognisable as the same claim.
    fn release(&self, claim: SessionClaim) -> BoxFuture<'static, Result<(), GateError>>;
    /// Called periodically (the idle watcher) and once at shutdown with the
    /// number of live claims — the sessions that hold one, the claims whose
    /// release is in flight and the claims still queued for release (the gate
    /// holds every one of them until its release completes); the gate repairs
    /// its durable state (stage 4 sets the interlock counter to the live
    /// count).
    fn reconcile(&self, node: &str, live: usize) -> BoxFuture<'static, Result<(), GateError>>;
}

/// A gate that never rejects and never counts: the stage-3 default until the
/// Kubernetes interlock lands in stage 4.
#[derive(Debug, Default, Clone, Copy)]
pub struct AlwaysAllowGate;

impl SessionGate for AlwaysAllowGate {
    fn acquire(&self, node: &str) -> BoxFuture<'static, Result<SessionClaim, GateError>> {
        let node = node.to_string();
        Box::pin(async move { Ok(SessionClaim::new(format!("always-allow:{node}"))) })
    }

    fn release(&self, _claim: SessionClaim) -> BoxFuture<'static, Result<(), GateError>> {
        Box::pin(async { Ok(()) })
    }

    fn reconcile(&self, _node: &str, _live: usize) -> BoxFuture<'static, Result<(), GateError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Initial and maximum backoff between release retries of a
/// [`ReleaseQueue`] worker.
const RELEASE_RETRY_INITIAL: Duration = Duration::from_millis(50);
const RELEASE_RETRY_MAX: Duration = Duration::from_secs(2);
/// How long a queued claim release is retried before it is given up on: the
/// claim is dropped (the next reconcile heals the gate's durable state) and
/// the error is logged.
pub const RELEASE_RETRY_DEADLINE: Duration = Duration::from_secs(300);
/// How many queued claim releases run at the same time.
const RELEASE_CONCURRENCY: usize = 8;

/// The retry backoff with ±20% jitter. Workers that failed at the same
/// moment would otherwise wake on the same interval and hammer the gate in
/// lockstep; the spread desynchronises them. The entropy is the nanosecond
/// part of the wall clock — no randomness dependency for a sleep duration,
/// and the bounds hold whatever the clock returns.
pub(crate) fn jittered_backoff(backoff: Duration) -> Duration {
    // `subsec_nanos` is 0..1e9; map it onto the ±20% window.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    let fraction = (nanos % 400_000_000) as f64 / 1_000_000_000.0;
    backoff.mul_f64(0.8 + fraction)
}

/// Last-resort release path: claims handed to this queue are released by
/// retry workers with backoff, so a cancelled session task (whose `Drop`
/// cannot await) never loses a release.
///
/// A supervisor task receives the queued claims and spawns one bounded task
/// per claim (at most [`RELEASE_CONCURRENCY`] at a time; the supervisor never
/// blocks on a worker, so the queue keeps receiving). A worker retries until
/// the release succeeds, the gate denies it (a policy decision — the claim is
/// dropped, the periodic reconcile heals the durable state) or
/// [`RELEASE_RETRY_DEADLINE`] passes (logged and dropped). Every attempt is
/// bounded by the gate timeout.
///
/// At shutdown `drop_sender` stops the intake and `shutdown` lets the workers
/// finish for up to the gate timeout; claims still queued or in flight are
/// *not* dropped — their workers keep running (detached) until they succeed
/// or give up, bounded by the retry deadline.
#[derive(Clone)]
pub struct ReleaseQueue {
    /// The sender half of the intake channel; taken at shutdown (the
    /// channel then closes once every `Shared` clone is gone — the listener
    /// owns the last one at its shutdown tail — and the supervisor's intake
    /// ends). `None` afterwards: `queue` logs and drops.
    tx: Option<tokio::sync::mpsc::UnboundedSender<SessionClaim>>,
    state: Arc<QueueState>,
}

impl ReleaseQueue {
    /// Spawn the supervisor and the per-claim release workers for `gate`.
    /// `gate_timeout` reads the current gate timeout per attempt (the
    /// injectable timing knobs apply to the workers like to every other
    /// gate path). `gate_mutex` serialises the gate calls of the whole
    /// listener (one at a time): each release attempt holds it only around
    /// the call, never across a backoff sleep. A worker `try_lock`s first and
    /// backs off when the mutex is busy, so foreground sessions (which go
    /// first) are not starved by the retry queue.
    pub fn spawn(
        gate: Arc<dyn SessionGate>,
        gate_timeout: impl Fn() -> Duration + Send + Sync + 'static,
        metrics: TcpMetricsHandle,
        gate_mutex: Arc<tokio::sync::Mutex<()>>,
    ) -> ReleaseQueue {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionClaim>();
        let state = Arc::new(QueueState::new(metrics.clone()));
        let state_supervisor = Arc::clone(&state);
        // Shared with every worker: each reads the live gate timeout per attempt.
        let gate_timeout: Arc<dyn Fn() -> Duration + Send + Sync> = Arc::new(gate_timeout);
        tokio::spawn(async move {
            let semaphore = Arc::new(tokio::sync::Semaphore::new(RELEASE_CONCURRENCY));
            while let Some(claim) = rx.recv().await {
                // The permit is acquired here, in the intake loop: it bounds
                // the number of concurrent workers to [`RELEASE_CONCURRENCY`],
                // and each worker task only holds it (dropped when its release
                // settles). When every permit is busy the intake waits for one,
                // pausing the receive — but producers never block (the channel
                // is unbounded), so claims accumulate and are served as permits
                // free up.
                let Ok(permit) = Arc::clone(&semaphore).acquire_owned().await else {
                    break;
                };
                let state = Arc::clone(&state_supervisor);
                let gate = Arc::clone(&gate);
                let gate_mutex = Arc::clone(&gate_mutex);
                let gate_timeout = Arc::clone(&gate_timeout);
                tokio::spawn(async move {
                    let _permit = permit;
                    release_with_retry(
                        gate,
                        gate_timeout,
                        state.metrics.clone(),
                        gate_mutex,
                        claim,
                    )
                    .await;
                    state.leave();
                });
            }
            // The intake is closed: the workers finish detached, bounded by
            // the retry deadline. Waiting for them here would couple the
            // listener's shutdown to that deadline; `shutdown` waits.
        });
        ReleaseQueue {
            tx: Some(tx),
            state,
        }
    }

    /// Hand a claim to the retry workers. Callable from any thread and from
    /// `Drop`; the queue is unbounded, so this only fails once the queue is
    /// closed at shutdown (claims queued before the close are still served).
    /// A claim counts towards the queue depth (and the gauge) from this
    /// moment on.
    pub fn queue(&self, claim: SessionClaim) {
        // Counted before the send: a concurrent shutdown must see the claim
        // as pending even if its send races the close.
        self.state.enter();
        // Clone: the error path still logs the claim id after the move.
        let closed = self
            .tx
            .as_ref()
            .is_none_or(|tx| tx.send(claim.clone()).is_err());
        if closed {
            self.state.leave();
            tracing::error!(
                claim = %claim.id(),
                "the claim release queue is closed; the release is lost"
            );
        }
    }

    /// Shutdown: stop the intake (the sender is dropped — the channel closes
    /// with the last `Shared` clone, which the listener holds at its
    /// shutdown tail) and wait — bounded by `timeout` — for the queued
    /// claims to leave the queue (released or given up). A timeout is not
    /// fatal: the remaining workers keep running detached, bounded by
    /// [`RELEASE_RETRY_DEADLINE`]; aborting them would lose the releases.
    /// An empty queue returns at once.
    pub async fn shutdown(&mut self, timeout: Duration) {
        self.tx = None;
        if self.state.is_empty() {
            return;
        }
        // Wait on the *current* queue depth, not a one-shot event: a claim
        // that leaves the queue (crossing to zero) before this point still
        // unblocks the wait, because the `watch` channel always holds the
        // latest depth. `changed()` resolves at once when the current value
        // is already zero; otherwise it resolves when the depth next changes
        // (every `leave` publishes), and the loop re-checks the value rather
        // than trusting a single wake-up.
        let mut rx = self.state.drained.subscribe();
        let drained = tokio::time::timeout(timeout, async {
            loop {
                if *rx.borrow_and_update() == 0 {
                    return;
                }
                if rx.changed().await.is_err() {
                    // The sender is gone: the queue is closed and no further
                    // depth change can arrive.
                    return;
                }
            }
        })
        .await;
        if drained.is_err() {
            tracing::warn!(
                wait_seconds = timeout.as_secs(),
                "the claim release queue did not drain in time; the remaining releases continue in the background"
            );
        }
    }

    /// The number of claims waiting for a release retry (the gauge depth):
    /// the gate still holds them, so the reconcile counts them as live.
    pub fn pending(&self) -> usize {
        self.state.pending()
    }
}

/// The shared bookkeeping of one [`ReleaseQueue`]: the number of claims
/// waiting for a release retry (queued but not yet released or given up),
/// the drained signal and the metrics handle. The gauge is reported after
/// every change.
struct QueueState {
    /// The queued claims: incremented when a claim is queued (channel
    /// buffer included), decremented when its worker ends (released or
    /// given up).
    pending: StdMutex<usize>,
    /// The live queue depth, published on every change. A `watch` channel
    /// (not a one-shot `Notify`): `shutdown` waits on the *current* value, so
    /// a claim that leaves the queue before `shutdown` starts waiting still
    /// unblocks it — a `Notify` permit raised before the waiter registered
    /// would be missed and the shutdown would stall until its timeout.
    drained: tokio::sync::watch::Sender<usize>,
    metrics: TcpMetricsHandle,
}

impl QueueState {
    fn new(metrics: TcpMetricsHandle) -> QueueState {
        let (drained, _) = tokio::sync::watch::channel(0usize);
        QueueState {
            pending: StdMutex::new(0),
            drained,
            metrics,
        }
    }

    fn enter(&self) {
        // Published under the same lock as the count: a reader sees a depth
        // consistent with the counter, and the last `leave` always publishes
        // the zero the shutdown waits for. `send_replace` (not `send`): the
        // value must update even when no receiver is subscribed yet (the
        // shutdown subscribes after the queue was filled), which `send`
        // refuses when the receiver count is zero.
        let pending = {
            let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
            *pending += 1;
            self.drained.send_replace(*pending);
            *pending
        };
        self.metrics.set_release_queue_depth(pending);
    }

    fn leave(&self) {
        let pending = {
            let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
            *pending -= 1;
            self.drained.send_replace(*pending);
            *pending
        };
        self.metrics.set_release_queue_depth(pending);
    }

    fn pending(&self) -> usize {
        *self.pending.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn is_empty(&self) -> bool {
        self.pending() == 0
    }
}

/// Retry one claim's release until it succeeds, the gate denies it (the
/// claim is dropped; the periodic reconcile heals the durable state) or the
/// retry deadline passes (logged and dropped). Every attempt is bounded by
/// the gate timeout and serialised against the listener's other gate calls by
/// `gate_mutex` — the worker `try_lock`s first and backs off when the mutex
/// is busy, so foreground sessions go first; the mutex is held only around
/// the call, never across a backoff sleep. Failures and timeouts are counted
/// by [`TcpMetricsHandle::release_retry`].
async fn release_with_retry(
    gate: Arc<dyn SessionGate>,
    gate_timeout: Arc<dyn Fn() -> Duration + Send + Sync>,
    metrics: TcpMetricsHandle,
    gate_mutex: Arc<tokio::sync::Mutex<()>>,
    claim: SessionClaim,
) {
    let deadline = tokio::time::Instant::now() + RELEASE_RETRY_DEADLINE;
    let mut backoff = RELEASE_RETRY_INITIAL;
    loop {
        // The worker `try_lock`s first: a foreground gate call (a session's
        // acquire or release, the reconcile) has priority, so the retry queue
        // never starves it. When the mutex is busy the attempt backs off and
        // retries — it does not queue behind the foreground caller. Once the
        // mutex is held the gate timeout starts fresh; the mutex is held only
        // around the call, never across the backoff sleep.
        let Ok(_gate) = gate_mutex.try_lock() else {
            // Not a release failure or timeout: the metric counts those. The
            // worker just yields to the foreground caller and retries.
            tracing::debug!(
                claim = %claim.id(),
                "the gate mutex is busy with a foreground call; the queued release backs off"
            );
            if tokio::time::Instant::now() >= deadline {
                tracing::error!(
                    claim = %claim.id(),
                    retry_seconds = RELEASE_RETRY_DEADLINE.as_secs(),
                    "the queued claim release outlived the retry deadline; dropping the claim (the reconcile heals the state)"
                );
                return;
            }
            tokio::time::sleep(jittered_backoff(backoff)).await;
            backoff = (backoff * 2).min(RELEASE_RETRY_MAX);
            continue;
        };
        let timeout = gate_timeout();
        let result = tokio::time::timeout(timeout, gate.release(claim.clone())).await;
        drop(_gate);
        match result {
            Ok(Ok(())) => {
                tracing::debug!(claim = %claim.id(), "the queued claim release succeeded");
                return;
            }
            Ok(Err(err @ GateError::Denied(_))) => {
                // A policy decision: retrying would not change the outcome.
                // The claim is dropped; the gate's next reconcile (periodic
                // or at shutdown) heals its durable state.
                tracing::warn!(
                    claim = %claim.id(),
                    error = %err,
                    "the gate denied the queued claim release; dropping the claim (the reconcile heals the state)"
                );
                return;
            }
            Ok(Err(err)) => {
                metrics.release_retry();
                tracing::warn!(
                    claim = %claim.id(),
                    error = %err,
                    "the queued claim release failed; retrying"
                );
            }
            Err(_) => {
                metrics.release_retry();
                tracing::warn!(
                    claim = %claim.id(),
                    timeout_seconds = timeout.as_secs(),
                    "the queued claim release timed out; retrying"
                );
            }
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::error!(
                claim = %claim.id(),
                retry_seconds = RELEASE_RETRY_DEADLINE.as_secs(),
                "the queued claim release outlived the retry deadline; dropping the claim (the reconcile heals the state)"
            );
            return;
        }
        tokio::time::sleep(jittered_backoff(backoff)).await;
        backoff = (backoff * 2).min(RELEASE_RETRY_MAX);
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    //! A controllable gate for the gate and TCP tests.
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex as StdMutex,
    };

    use super::{BoxFuture, GateError, SessionClaim, SessionGate};

    #[derive(Default)]
    struct State {
        acquires: AtomicUsize,
        release_attempts: AtomicUsize,
        releases: AtomicUsize,
        /// The next N release attempts fail with `Unavailable`; after them
        /// the releases succeed (the retry tests).
        fail_releases: StdMutex<usize>,
        /// The next N acquires park forever (only the injected gate timeout
        /// can end them).
        hang_acquires: StdMutex<usize>,
        /// How many acquires consumed a queued hang (the test waits for this
        /// to know a hang is in effect before steering the next acquire).
        hung_acquires: AtomicUsize,
        /// The next N acquires park until the test unhangs them (the
        /// concurrency tests steer the exact moment the acquire completes).
        park_acquires: StdMutex<usize>,
        /// Set when parked acquires should proceed.
        unhang_acquires: AtomicBool,
        /// How many acquires consumed a queued park and parked.
        parked_acquires: AtomicUsize,
        /// The next N release attempts park forever (only an abort of the
        /// awaiting task, or the injected gate timeout, can end them).
        hang_releases: StdMutex<usize>,
        /// How many release attempts consumed a queued hang and parked (the
        /// test waits for this to know the release is in flight before
        /// aborting the awaiting task).
        hung_releases: AtomicUsize,
        /// The next N release attempts deny with `Unavailable` (the
        /// give-up paths: the retry deadline and the `Denied` verdict).
        deny_releases: StdMutex<usize>,
        /// Queued reasons for the next acquire calls to deny.
        deny_acquire: StdMutex<Vec<String>>,
        /// Recorded `(node, live)` pairs of every reconcile call.
        reconciles: StdMutex<Vec<(String, usize)>>,
    }

    /// A gate the tests steer: deny or hang acquires, fail the next N
    /// releases, and record reconcile calls.
    #[derive(Clone, Default)]
    pub struct FakeGate {
        state: Arc<State>,
    }

    impl FakeGate {
        pub fn new() -> FakeGate {
            FakeGate::default()
        }

        /// Deny the next `count` acquires with `reason`.
        pub fn deny_acquires(&self, count: usize, reason: &str) {
            self.state
                .deny_acquire
                .lock()
                .unwrap()
                .extend(std::iter::repeat_n(reason.to_string(), count));
        }

        /// Fail the next `count` release attempts (a retrying caller
        /// succeeds after them).
        pub fn fail_releases(&self, count: usize) {
            *self.state.fail_releases.lock().unwrap() = count;
        }

        /// Make the next `count` acquires hang forever.
        pub fn hang_acquires(&self, count: usize) {
            *self.state.hang_acquires.lock().unwrap() = count;
        }

        /// How many acquires consumed a queued hang and parked.
        pub fn hung_acquires(&self) -> usize {
            self.state.hung_acquires.load(Ordering::SeqCst)
        }

        /// Make the next `count` acquires park until [`unhang_acquires`]
        /// fires (the concurrency tests steer the exact moment the acquire
        /// completes: a reconcile waiting on the gate mutex observes the
        /// stored claim only after the acquire finishes).
        pub fn park_acquires(&self, count: usize) {
            *self.state.park_acquires.lock().unwrap() = count;
        }

        /// Let every parked acquire proceed.
        pub fn unhang_acquires(&self) {
            self.state.unhang_acquires.store(true, Ordering::SeqCst);
        }

        /// How many acquires consumed a queued park and parked.
        pub fn parked_acquires(&self) -> usize {
            self.state.parked_acquires.load(Ordering::SeqCst)
        }

        /// Make the next `count` release attempts hang forever (only an
        /// abort of the awaiting task, or the injected gate timeout, ends
        /// them).
        pub fn hang_releases(&self, count: usize) {
            *self.state.hang_releases.lock().unwrap() = count;
        }

        /// How many release attempts consumed a queued hang and parked.
        pub fn hung_releases(&self) -> usize {
            self.state.hung_releases.load(Ordering::SeqCst)
        }

        /// Deny the next `count` release attempts with `Denied` (the
        /// give-up path: the worker stops retrying).
        pub fn deny_releases(&self, count: usize) {
            *self.state.deny_releases.lock().unwrap() = count;
        }

        pub fn acquires(&self) -> usize {
            self.state.acquires.load(Ordering::SeqCst)
        }

        pub fn release_attempts(&self) -> usize {
            self.state.release_attempts.load(Ordering::SeqCst)
        }

        /// Successful releases.
        pub fn releases(&self) -> usize {
            self.state.releases.load(Ordering::SeqCst)
        }

        /// The recorded reconcile calls as `(node, live)` pairs.
        pub fn reconciles(&self) -> Vec<(String, usize)> {
            self.state.reconciles.lock().unwrap().clone()
        }
    }

    impl SessionGate for FakeGate {
        fn acquire(&self, node: &str) -> BoxFuture<'static, Result<SessionClaim, GateError>> {
            let state = Arc::clone(&self.state);
            let node = node.to_string();
            Box::pin(async move {
                // Consume a queued hang: only the injected gate timeout ends
                // it, so the future parks until then.
                let hung = {
                    let mut pending = state.hang_acquires.lock().unwrap();
                    if *pending > 0 {
                        *pending -= 1;
                        true
                    } else {
                        false
                    }
                };
                if hung {
                    // Counted after the consumption: observing this means
                    // the queued hang is definitely in effect.
                    state.hung_acquires.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                    unreachable!("the injected gate timeout ends a hung acquire");
                }
                // Consume a queued park: the acquire sleeps until the test
                // unhangs it (polling: the flag may be set before the park
                // starts, and a one-shot signal would be consumed by one
                // acquirer only).
                let parked = {
                    let mut pending = state.park_acquires.lock().unwrap();
                    if *pending > 0 {
                        *pending -= 1;
                        true
                    } else {
                        false
                    }
                };
                if parked {
                    // Counted after the consumption: observing this means
                    // the queued park is definitely in effect.
                    state.parked_acquires.fetch_add(1, Ordering::SeqCst);
                    while !state.unhang_acquires.load(Ordering::SeqCst) {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                }
                // Consume a queued denial (pop under one lock: concurrent
                // acquires must not pop the same reason twice).
                let denied = {
                    let mut queue = state.deny_acquire.lock().unwrap();
                    if queue.is_empty() {
                        None
                    } else {
                        Some(queue.remove(0))
                    }
                };
                if let Some(reason) = denied {
                    return Err(GateError::Denied(reason));
                }
                state.acquires.fetch_add(1, Ordering::SeqCst);
                Ok(SessionClaim::new(format!("fake:{node}")))
            })
        }

        fn release(&self, _claim: SessionClaim) -> BoxFuture<'static, Result<(), GateError>> {
            let state = Arc::clone(&self.state);
            Box::pin(async move {
                state.release_attempts.fetch_add(1, Ordering::SeqCst);
                // Consume a queued hang: the future parks until an abort of
                // the awaiting task (or the injected gate timeout) ends it.
                let hung = {
                    let mut pending = state.hang_releases.lock().unwrap();
                    if *pending > 0 {
                        *pending -= 1;
                        true
                    } else {
                        false
                    }
                };
                if hung {
                    // Counted after the consumption: observing this means
                    // the queued hang is definitely in effect.
                    state.hung_releases.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                    unreachable!("an abort of the awaiting task ends a hung release");
                }
                // Consume a queued denial (a policy decision): the worker
                // must stop retrying.
                let denied = {
                    let mut pending = state.deny_releases.lock().unwrap();
                    if *pending > 0 {
                        *pending -= 1;
                        true
                    } else {
                        false
                    }
                };
                if denied {
                    return Err(GateError::Denied(
                        "the test gate denies this release".to_string(),
                    ));
                }
                // Consume a queued failure when one is pending; after the
                // queued failures the releases succeed (the retry tests).
                let failed = {
                    let mut pending = state.fail_releases.lock().unwrap();
                    if *pending > 0 {
                        *pending -= 1;
                        true
                    } else {
                        false
                    }
                };
                if failed {
                    return Err(GateError::Unavailable(
                        "the test gate fails this release".to_string(),
                    ));
                }
                state.releases.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }

        fn reconcile(&self, node: &str, live: usize) -> BoxFuture<'static, Result<(), GateError>> {
            let state = Arc::clone(&self.state);
            let node = node.to_string();
            Box::pin(async move {
                state.reconciles.lock().unwrap().push((node, live));
                Ok(())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    // The gate contract the TCP trigger relies on: claim identity, the
    // no-op default gate, the error variants and the retrying release queue.
    use super::testutil::FakeGate;
    use super::*;

    #[tokio::test]
    async fn always_allow_grants_a_claim_permitting_the_node() {
        let gate = AlwaysAllowGate;
        let claim = gate.acquire("desktop").await.expect("always allowed");
        assert_eq!(claim.id(), "always-allow:desktop");
        gate.release(claim).await.expect("release is a no-op");
        gate.reconcile("desktop", 0)
            .await
            .expect("reconcile is a no-op");
    }

    #[test]
    fn every_claim_instance_carries_a_unique_serial() {
        // The trait contract: a release may repeat for the same claim, so a
        // repeated call must always be recognisable as the same claim — no
        // two claim instances ever share a serial, even with equal ids.
        let first = SessionClaim::new("same-id".to_string());
        let second = SessionClaim::new("same-id".to_string());
        assert_eq!(first.id(), second.id());
        assert_ne!(first.serial(), second.serial());
        let third = first.clone();
        assert_eq!(third.serial(), first.serial());
    }

    #[test]
    fn the_jittered_backoff_stays_within_its_bounds_and_varies() {
        // ±20%: every jittered backoff stays inside [0.8x, 1.2x] (the retry
        // storm stays bounded) and the samples actually vary (a constant
        // would synchronise the workers' retries).
        let base = Duration::from_millis(50);
        let samples: Vec<Duration> = (0..1000).map(|_| jittered_backoff(base)).collect();
        for sample in &samples {
            assert!(
                *sample >= Duration::from_millis(40) && *sample <= Duration::from_millis(60),
                "the jittered backoff left its ±20% bounds: {sample:?}"
            );
        }
        let mut distinct = samples.clone();
        distinct.sort();
        distinct.dedup();
        assert!(
            distinct.len() > 1,
            "the jitter never varied across 1000 samples"
        );
    }

    #[test]
    fn the_error_variants_display_with_their_reason() {
        assert_eq!(
            GateError::Denied("at the limit".to_string()).to_string(),
            "denied: at the limit"
        );
        assert_eq!(
            GateError::Unavailable("gate unreachable".to_string()).to_string(),
            "unavailable: gate unreachable"
        );
    }

    #[tokio::test]
    async fn the_release_queue_retries_a_failed_release_until_it_succeeds() {
        let fake = FakeGate::new();
        let gate: Arc<dyn SessionGate> = Arc::new(fake.clone());
        let claim = gate.acquire("desktop").await.expect("acquire");
        // The first two attempts fail; the worker must retry until the third
        // succeeds (backoff: 50 ms, 100 ms).
        fake.fail_releases(2);
        let queue = ReleaseQueue::spawn(
            Arc::clone(&gate),
            || Duration::from_secs(5),
            TcpMetricsHandle::new("test"),
            Arc::new(tokio::sync::Mutex::new(())),
        );
        queue.queue(claim);
        for _ in 0..200 {
            if fake.releases() == 1 && fake.release_attempts() == 3 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!(
            "the release was never retried to success (attempts {}, released {})",
            fake.release_attempts(),
            fake.releases()
        );
    }

    #[tokio::test]
    async fn the_release_queue_gives_up_on_a_denied_release() {
        // A `Denied` verdict is a policy decision: the worker stops at the
        // first attempt (a retry would not change the outcome) and the claim
        // is dropped — the next reconcile heals the gate's durable state.
        let fake = FakeGate::new();
        fake.deny_releases(1);
        let gate: Arc<dyn SessionGate> = Arc::new(fake.clone());
        let claim = gate.acquire("desktop").await.expect("acquire");
        let mut queue = ReleaseQueue::spawn(
            Arc::clone(&gate),
            || Duration::from_secs(5),
            TcpMetricsHandle::new("test"),
            Arc::new(tokio::sync::Mutex::new(())),
        );
        queue.queue(claim);
        // The single attempt settles and the queue drains.
        queue.shutdown(Duration::from_secs(5)).await;
        assert_eq!(
            fake.release_attempts(),
            1,
            "a denied release must not be retried"
        );
        assert_eq!(queue.pending(), 0);
    }

    #[tokio::test]
    async fn the_release_queue_shutdown_waits_for_the_queued_release() {
        // The first attempt fails; the retry succeeds after the backoff. The
        // shutdown must not return while a claim is still queued.
        let fake = FakeGate::new();
        fake.fail_releases(1);
        let gate: Arc<dyn SessionGate> = Arc::new(fake.clone());
        let claim = gate.acquire("desktop").await.expect("acquire");
        let mut queue = ReleaseQueue::spawn(
            Arc::clone(&gate),
            || Duration::from_secs(5),
            TcpMetricsHandle::new("test"),
            Arc::new(tokio::sync::Mutex::new(())),
        );
        queue.queue(claim);
        queue.shutdown(Duration::from_secs(5)).await;
        assert_eq!(fake.releases(), 1);
        assert_eq!(fake.release_attempts(), 2);
        assert_eq!(queue.pending(), 0);
    }

    #[tokio::test]
    async fn an_empty_release_queue_shuts_down_at_once() {
        let fake = FakeGate::new();
        let gate: Arc<dyn SessionGate> = Arc::new(fake.clone());
        let mut queue = ReleaseQueue::spawn(
            Arc::clone(&gate),
            || Duration::from_secs(5),
            TcpMetricsHandle::new("test"),
            Arc::new(tokio::sync::Mutex::new(())),
        );
        // An empty queue has nothing to wait for: the shutdown returns
        // immediately (a long timeout would otherwise hang the caller).
        tokio::time::timeout(
            Duration::from_millis(100),
            queue.shutdown(Duration::from_secs(60)),
        )
        .await
        .expect("the shutdown of an empty queue returns at once");
        assert_eq!(queue.pending(), 0);
    }

    #[tokio::test]
    async fn the_shutdown_waits_for_a_claim_queued_after_an_earlier_zero_crossing() {
        // The stale-permit regression: a claim drains to zero (an "earlier
        // zero-crossing") and only then is another claim queued. The shutdown
        // must still wait for the second claim — a one-shot "drained" signal
        // raised by the first crossing must not let the shutdown skip the
        // wait (with a `Notify`, the permit stored by the first crossing would
        // be consumed by the shutdown's first `notified()` and it would return
        // at once with the second claim still queued). The second claim's
        // release hangs, so the shutdown can only finish by waiting out its
        // timeout: that it does prove the wait was not skipped.
        let fake = FakeGate::new();
        let gate: Arc<dyn SessionGate> = Arc::new(fake.clone());
        let claim_a = gate.acquire("desktop").await.expect("acquire A");
        let mut queue = ReleaseQueue::spawn(
            Arc::clone(&gate),
            || Duration::from_secs(5),
            TcpMetricsHandle::new("test"),
            Arc::new(tokio::sync::Mutex::new(())),
        );
        // The first claim drains to zero: the earlier zero-crossing.
        queue.queue(claim_a);
        for _ in 0..200 {
            if queue.pending() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            queue.pending(),
            0,
            "the first claim must drain before the test proceeds"
        );

        // A second claim whose release never completes: the queue stays at
        // depth one for the whole shutdown.
        fake.hang_releases(1);
        let claim_b = gate.acquire("desktop").await.expect("acquire B");
        queue.queue(claim_b);
        assert_eq!(queue.pending(), 1);

        // The shutdown must wait out its timeout (the second claim is still
        // pending), not return at once on the earlier crossing's signal.
        let timeout = Duration::from_millis(600);
        let start = std::time::Instant::now();
        queue.shutdown(timeout).await;
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(300),
            "the shutdown skipped the wait for the pending claim (returned after {elapsed:?})"
        );
        assert_eq!(
            queue.pending(),
            1,
            "the hung claim is still queued after the shutdown"
        );
    }

    #[tokio::test]
    async fn the_fake_gate_records_reconcile_calls() {
        let gate = FakeGate::new();
        gate.reconcile("desktop", 3).await.expect("reconcile");
        gate.reconcile("desktop", 0).await.expect("reconcile");
        assert_eq!(
            gate.reconciles(),
            vec![("desktop".to_string(), 3), ("desktop".to_string(), 0)]
        );
    }
}
