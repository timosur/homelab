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
//!   gate-owned mpsc channel whose worker retries the release with backoff
//!   until it succeeds, so cancellation never loses a release.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;

use crate::metrics::TcpMetricsHandle;

/// An acquired session claim. Stage 4 will carry the interlock ownership
/// token; stage 3 treats it as opaque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionClaim {
    id: String,
}

impl SessionClaim {
    pub fn new(id: impl Into<String>) -> SessionClaim {
        SessionClaim { id: id.into() }
    }

    pub fn id(&self) -> &str {
        &self.id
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
pub trait SessionGate: Send + Sync + 'static {
    /// Claim a session for `node`. [`GateError::Denied`] rejects the
    /// connection (banner + close); [`GateError::Unavailable`] tells the
    /// client to try again.
    fn acquire(&self, node: &str) -> BoxFuture<'static, Result<SessionClaim, GateError>>;
    /// Drop a claim exactly once: the session ended or went idle. The claim
    /// is moved in so a failed release can be retried with the same token.
    fn release(&self, claim: SessionClaim) -> BoxFuture<'static, Result<(), GateError>>;
    /// Called periodically (the idle watcher) and once at shutdown with the
    /// number of live sessions; the gate repairs its durable state (stage 4
    /// sets the interlock counter to the live count).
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

/// Initial and maximum backoff between release retries of the
/// [`ReleaseQueue`] worker.
const RELEASE_RETRY_INITIAL: Duration = Duration::from_millis(50);
const RELEASE_RETRY_MAX: Duration = Duration::from_secs(2);

/// Last-resort release path: claims handed to this queue are released by a
/// worker task with retry and backoff, so a cancelled session task (whose
/// `Drop` cannot await) never loses a release.
#[derive(Clone)]
pub struct ReleaseQueue {
    tx: tokio::sync::mpsc::UnboundedSender<SessionClaim>,
}

impl ReleaseQueue {
    /// Spawn the retry worker for `gate`. Every release attempt is bounded by
    /// `gate_timeout`; a failed attempt is retried with exponential backoff
    /// (counted by `metrics.release_retry`).
    pub fn spawn(
        gate: Arc<dyn SessionGate>,
        gate_timeout: Duration,
        metrics: TcpMetricsHandle,
    ) -> ReleaseQueue {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionClaim>();
        tokio::spawn(async move {
            while let Some(claim) = rx.recv().await {
                let mut backoff = RELEASE_RETRY_INITIAL;
                loop {
                    match tokio::time::timeout(gate_timeout, gate.release(claim.clone())).await {
                        Ok(Ok(())) => break,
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
                                timeout_seconds = gate_timeout.as_secs(),
                                "the queued claim release timed out; retrying"
                            );
                        }
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(RELEASE_RETRY_MAX);
                }
            }
        });
        ReleaseQueue { tx }
    }

    /// Hand a claim to the retry worker. Callable from any thread and from
    /// `Drop`; the queue is unbounded, so this only fails once the worker is
    /// gone (process shutdown).
    pub fn queue(&self, claim: SessionClaim) {
        // Clone: the error path still logs the claim id after the move.
        if self.tx.send(claim.clone()).is_err() {
            tracing::error!(
                claim = %claim.id(),
                "the claim release queue is closed; the release is lost"
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    //! A controllable gate for the gate and TCP tests.
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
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
        /// The next N release attempts park forever (only an abort of the
        /// awaiting task, or the injected gate timeout, can end them).
        hang_releases: StdMutex<usize>,
        /// How many release attempts consumed a queued hang and parked (the
        /// test waits for this to know the release is in flight before
        /// aborting the awaiting task).
        hung_releases: AtomicUsize,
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
            Duration::from_secs(5),
            TcpMetricsHandle::new("test"),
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
