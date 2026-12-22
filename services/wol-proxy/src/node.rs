//! Per-node wake state machine with single-flight wake.
//!
//! Each node has a phase (`Sleeping`, `Waking`, `Ready`). Concurrent callers
//! of [`Node::wake`] share one in-flight wake: the first caller runs the wake
//! chain and the readiness wait, later callers await the same outcome instead
//! of sending duplicate packets. The phase returns to `Sleeping` when the
//! wake fails or times out, so the next caller retries. `Ready` is verified
//! again on every `wake()` (a node that went back to sleep is woken again,
//! see [`Node::mark_asleep`]). If the running wake is
//! cancelled (shutdown, dropped task), waiters are released with
//! [`WakeError::Interrupted`] and the phase resets.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use futures_util::future::BoxFuture;
use tokio::sync::oneshot;

use crate::config::NodeConfig;
use crate::metrics;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Sleeping,
    Waking,
    Ready,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum WakeError {
    #[error("wake failed: {0}")]
    Failed(String),
    #[error("node did not become ready within {0}s")]
    Timeout(u64),
    /// The in-flight wake was dropped (e.g. shutdown) before finishing.
    #[error("wake was interrupted")]
    Interrupted,
}

/// The wake chain: send the packet(s) for this node.
type WakeFn = Arc<dyn Fn(Arc<NodeConfig>) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;
/// The readiness check: true once the node accepts traffic again.
type ReadyFn = Arc<dyn Fn(Arc<NodeConfig>) -> BoxFuture<'static, bool> + Send + Sync>;

/// Shared handle to one configured node.
#[derive(Clone)]
pub struct Node {
    inner: Arc<Inner>,
}

struct Inner {
    config: NodeConfig,
    /// Guarded by `state`; the lock is never held across an await point.
    state: StdMutex<InnerState>,
    /// Time of the last `Ready` re-check via [`Node::ensure_ready`]; the
    /// re-check runs at most once per [`READY_RECHECK_WINDOW`].
    ready_checked: StdMutex<Option<std::time::Instant>>,
    /// Set by [`Node::mark_asleep`] until packets were sent: a machine that is
    /// going down may still pass its readiness checks for a moment.
    must_send: AtomicBool,
    wake: WakeFn,
    ready: ReadyFn,
}

/// Window for the `Ready` re-check of [`Node::ensure_ready`]: a node that
/// claims to be ready is verified at most once per this window, so request
/// traffic cannot turn the readiness check into a per-request probe.
const READY_RECHECK_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// How often a wake sends its packets again while the node is not ready: one
/// can get lost, or reach a machine that is still going down.
const RESEND_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

enum InnerState {
    Sleeping,
    /// A wake is in flight; joiners push a sender and await the outcome.
    Waking(Vec<oneshot::Sender<Result<(), WakeError>>>),
    Ready,
}

impl Node {
    /// Build a node from configuration with the real wake and readiness
    /// chains. `agent` carries the agent endpoints and token the `wol-agent`
    /// method needs.
    pub fn new(config: NodeConfig, agent: Arc<crate::wake::AgentClientSettings>) -> Node {
        Node {
            inner: Arc::new(Inner {
                wake: Arc::new(move |config| {
                    let agent = agent.clone();
                    Box::pin(async move { crate::wake::wake_node(config, &agent).await })
                }),
                ready: Arc::new(|config| {
                    Box::pin(async move { crate::readiness::node_ready(&config).await })
                }),
                config,
                state: StdMutex::new(InnerState::Sleeping),
                ready_checked: StdMutex::new(None),
                must_send: AtomicBool::new(false),
            }),
        }
    }

    /// Build a node with injected wake/readiness closures (tests).
    #[cfg(test)]
    pub fn with_fns(
        config: NodeConfig,
        wake: impl Fn(Arc<NodeConfig>) -> BoxFuture<'static, Result<(), String>> + Send + Sync + 'static,
        ready: impl Fn(Arc<NodeConfig>) -> BoxFuture<'static, bool> + Send + Sync + 'static,
    ) -> Node {
        Node {
            inner: Arc::new(Inner {
                wake: Arc::new(wake),
                ready: Arc::new(ready),
                config,
                state: StdMutex::new(InnerState::Sleeping),
                ready_checked: StdMutex::new(None),
                must_send: AtomicBool::new(false),
            }),
        }
    }

    pub fn name(&self) -> &str {
        &self.inner.config.name
    }

    /// Current phase; safe to call from async code (the lock is never held
    /// across an await point).
    pub fn phase(&self) -> Phase {
        match &*self
            .inner
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
        {
            InnerState::Sleeping => Phase::Sleeping,
            InnerState::Waking(_) => Phase::Waking,
            InnerState::Ready => Phase::Ready,
        }
    }

    /// Number of callers waiting on an in-flight wake (tests).
    #[cfg(test)]
    pub fn waiter_count(&self) -> usize {
        match &*self
            .inner
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
        {
            InnerState::Waking(waiters) => waiters.len(),
            InnerState::Sleeping | InnerState::Ready => 0,
        }
    }

    /// Wake the node and wait until it is ready. Concurrent callers share the
    /// first caller's wake and all receive the same outcome.
    ///
    /// `Ready` is not terminal: before short-circuiting, the readiness check
    /// runs again. A node that went back to sleep is marked `Sleeping` and
    /// woken again, so a stale `Ready` can never serve requests forever.
    pub async fn wake(&self) -> Result<(), WakeError> {
        let is_ready = matches!(
            *self
                .inner
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
            InnerState::Ready
        );
        if is_ready {
            if self.check_ready().await {
                return Ok(());
            }
            tracing::info!(node = %self.name(), "readiness re-check failed; waking again");
            self.mark_asleep();
        }
        let join = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            match &mut *state {
                InnerState::Ready => return Ok(()),
                InnerState::Waking(waiters) => {
                    let (tx, rx) = oneshot::channel();
                    waiters.push(tx);
                    Some(rx)
                }
                InnerState::Sleeping => {
                    *state = InnerState::Waking(Vec::new());
                    None
                }
            }
        };
        if let Some(rx) = join {
            // The running wake finishes the outcome for us; if it was dropped
            // first, the drop guard releases us with Interrupted.
            return rx.await.unwrap_or(Err(WakeError::Interrupted));
        }
        metrics::set_phase(self.name(), 1);

        // We run the single flight. The guard resets the phase and releases
        // waiters if this task is cancelled before `finish` runs.
        let _guard = WakeGuard {
            inner: self.inner.clone(),
        };
        let outcome = self.run().await;
        self.finish(outcome.clone());
        outcome
    }

    /// Run the configured readiness check once, without changing the phase.
    async fn check_ready(&self) -> bool {
        (self.inner.ready)(Arc::new(self.inner.config.clone())).await
    }

    /// At process start: a node that is already up counts as `Ready`, so the
    /// first requests do not treat it as asleep. Never sends packets.
    pub async fn detect_ready(&self) {
        if !self.has_checks() || !self.check_ready().await {
            return;
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if matches!(*state, InnerState::Sleeping) && !self.inner.must_send.load(Ordering::SeqCst) {
            *state = InnerState::Ready;
            drop(state);
            metrics::set_phase(self.name(), 2);
        }
    }

    /// Without a check, "ready" only means that a packet was sent.
    fn has_checks(&self) -> bool {
        self.inner
            .config
            .ready
            .as_ref()
            .is_some_and(|ready| ready.tcp.is_some() || ready.kubernetes_node_ready == Some(true))
    }

    /// Force the node back to `Sleeping`. Triggers call this when they saw
    /// the node go away from outside; an in-flight wake is left alone. The
    /// next wake sends packets even when the node still seems ready.
    pub fn mark_asleep(&self) {
        self.inner.must_send.store(true, Ordering::SeqCst);
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if matches!(*state, InnerState::Ready) {
            *state = InnerState::Sleeping;
            drop(state);
            metrics::set_phase(self.name(), 0);
        }
    }

    /// Like [`wake`](Self::wake) but for callers that only care about the
    /// node being ready: while the phase is `Ready` the readiness check is
    /// re-run at most once per 10 seconds (so a node that died does not
    /// hammer the readiness check on every request) and a failed re-check
    /// falls through into the wake flow. Other phases return as-is:
    /// `Waking` (an in-flight wake finishes it) and `Sleeping`
    /// ([`wake`](Self::wake) handles it, including the single flight).
    ///
    /// Returns whether the node is ready after the call.
    pub async fn ensure_ready(&self) -> bool {
        if !matches!(
            *self
                .inner
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
            InnerState::Ready
        ) {
            return false;
        }
        // Re-check Ready at most once per 10 seconds. The Instant is taken
        // before the (possibly slow) readiness check, so concurrent callers
        // within the window do not all run their own check.
        let due = {
            let mut last = self
                .inner
                .ready_checked
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            let now = std::time::Instant::now();
            if last.is_some_and(|last| now.duration_since(last) < READY_RECHECK_WINDOW) {
                false
            } else {
                *last = Some(now);
                true
            }
        };
        if due {
            if self.check_ready().await {
                return true;
            }
            tracing::info!(node = %self.name(), "readiness re-check failed; waking again");
            self.mark_asleep();
        }
        matches!(
            *self
                .inner
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
            InnerState::Ready
        )
    }

    /// Send the wake packet(s), then wait for readiness, sending again every
    /// [`RESEND_INTERVAL`]. A node that passes its readiness checks already
    /// (after a process start) needs no packet, unless it was marked asleep.
    /// The whole run — including every readiness check, which may block on
    /// network calls — is bounded by `wakeTimeoutSeconds`, so no single hung
    /// check can hold the node in `Waking` forever.
    async fn run(&self) -> Result<(), WakeError> {
        let timeout = std::time::Duration::from_secs(self.inner.config.wake_timeout_seconds);
        let run = async {
            let config = Arc::new(self.inner.config.clone());
            let must_send = &self.inner.must_send;
            if self.has_checks()
                && !must_send.load(Ordering::SeqCst)
                && (self.inner.ready)(config.clone()).await
                // It may have been marked asleep during the check.
                && !must_send.load(Ordering::SeqCst)
            {
                return Ok(());
            }
            (self.inner.wake)(config.clone())
                .await
                .map_err(WakeError::Failed)?;
            must_send.store(false, Ordering::SeqCst);
            let mut sent = tokio::time::Instant::now();
            let deadline = tokio::time::Instant::now()
                + std::time::Duration::from_secs(config.wake_timeout_seconds);
            let poll = std::time::Duration::from_secs(config.ready_poll_seconds);
            loop {
                if (self.inner.ready)(config.clone()).await {
                    return Ok(());
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(WakeError::Timeout(config.wake_timeout_seconds));
                }
                if sent.elapsed() >= RESEND_INTERVAL {
                    sent = tokio::time::Instant::now();
                    // An earlier packet may still do it: keep waiting.
                    let resend = (self.inner.wake)(config.clone());
                    let error = match tokio::time::timeout(RESEND_INTERVAL, resend).await {
                        Ok(Ok(())) => None,
                        Ok(Err(err)) => Some(err),
                        Err(_) => Some("timed out".to_string()),
                    };
                    if let Some(error) = error {
                        tracing::warn!(node = %self.name(), %error, "cannot resend the wake");
                    }
                }
                tokio::time::sleep(poll).await;
            }
        };
        match tokio::time::timeout(timeout, run).await {
            Ok(outcome) => outcome,
            Err(_) => Err(WakeError::Timeout(self.inner.config.wake_timeout_seconds)),
        }
    }

    /// Move the phase out of `Waking` and hand the outcome to every joiner.
    fn finish(&self, outcome: Result<(), WakeError>) {
        metrics::set_phase(self.name(), if outcome.is_ok() { 2 } else { 0 });
        let waiters = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            let previous = std::mem::replace(
                &mut *state,
                if outcome.is_ok() {
                    InnerState::Ready
                } else {
                    InnerState::Sleeping
                },
            );
            match previous {
                InnerState::Waking(waiters) => waiters,
                InnerState::Sleeping | InnerState::Ready => Vec::new(),
            }
        };
        for waiter in waiters {
            let _ = waiter.send(outcome.clone());
        }
    }
}

/// Resets the phase if the running wake is cancelled before `finish`.
struct WakeGuard {
    inner: Arc<Inner>,
}

impl Drop for WakeGuard {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if matches!(*state, InnerState::Waking(_)) {
            // Dropping the waiters releases them with Interrupted.
            *state = InnerState::Sleeping;
            // Reset the phase gauge: no wake is in flight anymore.
            drop(state);
            metrics::set_phase(self.inner.config.name.as_str(), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    // Ports the single-flight wake behavior of ProxyBackend.wake_and_wait
    // (wol_proxy/proxy.py: `_wake_lock` + `_state` machine, wake -> ready
    // poll -> timeout). The Python suite covered it indirectly through
    // tests/test_sandboxes.py (test_pending_sandbox_wakes_unready_node);
    // these Rust tests assert the shared-outcome and retry semantics
    // directly.
    use super::*;
    use crate::config::{ReadyConfig, WakeMethod};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn node_config() -> NodeConfig {
        NodeConfig {
            name: "desktop".to_string(),
            mac: "02:00:00:00:00:01".to_string(),
            broadcast: None,
            kubernetes_node: None,
            wake: vec![WakeMethod::WolUdp],
            ready: None,
            wake_timeout_seconds: 2,
            ready_poll_seconds: 1,
            sleep: None,
        }
    }

    fn always_ready() -> impl Fn(Arc<NodeConfig>) -> BoxFuture<'static, bool> + Send + Sync + 'static
    {
        |_| Box::pin(async { true })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_callers_share_one_wake() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let node = Node::with_fns(
            node_config(),
            move |_config| {
                let counter = counter.clone();
                Box::pin(async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    // Hold the wake open so every caller piles onto the flight.
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    Ok(())
                })
            },
            always_ready(),
        );

        let mut tasks = Vec::new();
        for _ in 0..5 {
            let node = node.clone();
            tasks.push(tokio::spawn(async move { node.wake().await }));
        }
        let results: Vec<_> = futures_util::future::join_all(tasks).await;
        for result in &results {
            assert!(
                result.as_ref().unwrap().is_ok(),
                "every caller must succeed: {result:?}"
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "wake must run exactly once"
        );
        assert_eq!(node.phase(), Phase::Ready);
    }

    #[tokio::test]
    async fn ready_node_short_circuits() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let node = Node::with_fns(
            node_config(),
            move |_config| {
                let counter = counter.clone();
                Box::pin(async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            },
            always_ready(),
        );
        node.wake().await.unwrap();
        node.wake().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(node.phase(), Phase::Ready);
    }

    #[tokio::test]
    async fn ready_node_that_became_unready_is_woken_again() {
        use std::sync::atomic::AtomicBool;

        let awake = Arc::new(AtomicBool::new(true));
        let ready_flag = awake.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let mut config = node_config();
        config.wake_timeout_seconds = 1;
        config.ready_poll_seconds = 1;
        let node = Node::with_fns(
            config,
            move |_config| {
                let counter = counter.clone();
                Box::pin(async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            },
            move |_config| {
                let ready_flag = ready_flag.clone();
                Box::pin(async move { ready_flag.load(Ordering::SeqCst) })
            },
        );

        node.wake().await.unwrap();
        assert_eq!(node.phase(), Phase::Ready);

        // The node goes away (crash, manual suspend) while phase says Ready.
        awake.store(false, Ordering::SeqCst);
        // The next wake must re-check, fall back to Sleeping and wake again.
        let result = node.wake().await;
        assert!(
            matches!(result, Err(WakeError::Timeout(_))),
            "the node never came back: {result:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2, "wake chain must re-run");
        assert_eq!(node.phase(), Phase::Sleeping);

        // The node is back: a wake now succeeds and stays Ready.
        awake.store(true, Ordering::SeqCst);
        node.wake().await.unwrap();
        assert_eq!(node.phase(), Phase::Ready);
    }

    #[test]
    fn mark_asleep_resets_a_ready_node() {
        let node = Node::with_fns(
            node_config(),
            |_| Box::pin(async { Ok(()) }),
            always_ready(),
        );
        assert_eq!(node.phase(), Phase::Sleeping);
        node.mark_asleep();
        assert_eq!(node.phase(), Phase::Sleeping);
    }

    #[tokio::test]
    async fn ensure_ready_rechecks_a_ready_node_at_most_once_per_window() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let checks = Arc::new(AtomicUsize::new(0));
        let counter = checks.clone();
        let node = Node::with_fns(
            node_config(),
            |_| Box::pin(async { Ok(()) }),
            move |_config| {
                let counter = counter.clone();
                Box::pin(async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    true
                })
            },
        );
        node.wake().await.unwrap();
        assert_eq!(node.phase(), Phase::Ready);
        // The wake run checked readiness once; the first ensure_ready
        // re-checks (Ready is not trusted blindly).
        assert!(node.ensure_ready().await);
        assert_eq!(checks.load(Ordering::SeqCst), 2);
        // Within the 10s window: no further readiness check, still Ready.
        assert!(node.ensure_ready().await);
        assert_eq!(checks.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn ensure_ready_falls_back_when_a_ready_node_died() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let awake = Arc::new(AtomicBool::new(true));
        let flag = awake.clone();
        let node = Node::with_fns(
            node_config(),
            |_| Box::pin(async { Ok(()) }),
            move |_config| {
                let flag = flag.clone();
                Box::pin(async move { flag.load(Ordering::SeqCst) })
            },
        );
        node.wake().await.unwrap();
        assert_eq!(node.phase(), Phase::Ready);

        // The node goes away: the re-check fails and the node falls back
        // to Sleeping (the caller then runs the wake flow).
        awake.store(false, Ordering::SeqCst);
        assert!(!node.ensure_ready().await);
        assert_eq!(node.phase(), Phase::Sleeping);

        // Not Ready: ensure_ready reports false without checking anything.
        assert!(!node.ensure_ready().await);
    }

    #[tokio::test]
    async fn failed_wake_releases_callers_and_allows_retry() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let node = Node::with_fns(
            node_config(),
            move |_config| {
                let counter = counter.clone();
                Box::pin(async move {
                    if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err("wol-udp failed".to_string())
                    } else {
                        Ok(())
                    }
                })
            },
            always_ready(),
        );

        let first = node.wake().await;
        assert!(matches!(first, Err(WakeError::Failed(_))));
        assert_eq!(
            node.phase(),
            Phase::Sleeping,
            "state must return to Sleeping"
        );

        let second = node.wake().await;
        assert!(second.is_ok());
        assert_eq!(node.phase(), Phase::Ready);
    }

    /// A node with a readiness check that passes and a wake chain that fails.
    fn healthy_node_without_relay() -> (Node, Arc<AtomicUsize>) {
        let sends = Arc::new(AtomicUsize::new(0));
        let counter = sends.clone();
        let mut config = node_config();
        config.ready = Some(ReadyConfig {
            tcp: Some("127.0.0.1:1".to_string()),
            kubernetes_node_ready: None,
        });
        let node = Node::with_fns(
            config,
            move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err("no relay".to_string()) })
            },
            always_ready(),
        );
        (node, sends)
    }

    #[tokio::test]
    async fn a_node_that_is_already_up_needs_no_packet() {
        let (node, sends) = healthy_node_without_relay();
        node.wake().await.unwrap();
        assert_eq!(node.phase(), Phase::Ready);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_node_that_is_up_at_start_is_detected_without_a_packet() {
        let (node, sends) = healthy_node_without_relay();
        node.detect_ready().await;
        assert_eq!(node.phase(), Phase::Ready);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        // A suspended host that still answers is not mistaken for ready.
        node.mark_asleep();
        node.detect_ready().await;
        assert_eq!(node.phase(), Phase::Sleeping);
    }

    #[tokio::test]
    async fn a_node_marked_asleep_gets_a_packet_although_it_still_answers() {
        // Whether this process used the node before the suspend or not.
        for used in [true, false] {
            let (node, sends) = healthy_node_without_relay();
            if used {
                node.wake().await.unwrap();
            }
            node.mark_asleep();
            // A failed send does not make its answers trustworthy either.
            for attempt in 1..=2 {
                let result = node.wake().await;
                assert!(matches!(result, Err(WakeError::Failed(_))), "{result:?}");
                assert_eq!(sends.load(Ordering::SeqCst), attempt);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_wake_packet_is_sent_again_and_a_failed_resend_is_no_failure() {
        let sends = Arc::new(AtomicUsize::new(0));
        let (counter, seen) = (sends.clone(), sends.clone());
        let mut config = node_config();
        config.wake_timeout_seconds = 300;
        let node = Node::with_fns(
            config,
            move |_| {
                let send = counter.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    match send {
                        1 => Err("no route".to_string()),
                        _ => Ok(()),
                    }
                })
            },
            // Only the third packet arrives.
            move |_| {
                let awake = seen.load(Ordering::SeqCst) >= 3;
                Box::pin(async move { awake })
            },
        );
        let started = tokio::time::Instant::now();
        node.wake().await.unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 3);
        assert_eq!(started.elapsed().as_secs(), 31);
    }

    #[tokio::test]
    async fn readiness_timeout_fails_the_shared_wake() {
        let node = Node::with_fns(
            node_config(),
            |_| Box::pin(async { Ok(()) }),
            |_| Box::pin(async { false }),
        );
        let started = std::time::Instant::now();
        let result = node.wake().await;
        assert!(matches!(result, Err(WakeError::Timeout(2))));
        assert!(started.elapsed() >= std::time::Duration::from_secs(2));
        assert_eq!(node.phase(), Phase::Sleeping);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_callers_all_get_the_failure() {
        let node = Node::with_fns(
            node_config(),
            |_| Box::pin(async { Err("boom".to_string()) }),
            always_ready(),
        );
        let tasks: Vec<_> = (0..3)
            .map(|_| {
                let node = node.clone();
                tokio::spawn(async move { node.wake().await })
            })
            .collect();
        for result in futures_util::future::join_all(tasks).await {
            assert!(matches!(result.unwrap(), Err(WakeError::Failed(_))));
        }
        assert_eq!(node.phase(), Phase::Sleeping);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelled_waker_releases_waiters_and_resets_phase() {
        let node = Node::with_fns(
            node_config(),
            |_config| {
                Box::pin(async {
                    // Never finishes until the task is cancelled.
                    std::future::pending::<()>().await;
                    #[allow(unreachable_code)]
                    Ok(())
                })
            },
            always_ready(),
        );

        let waker = {
            let node = node.clone();
            tokio::spawn(async move { node.wake().await })
        };
        // Wait until the waker has taken the Waking state.
        wait_until(|| node.phase() == Phase::Waking).await;

        let waiter = {
            let node = node.clone();
            tokio::spawn(async move { node.wake().await })
        };
        // Wait until the waiter has joined the flight.
        wait_until(|| node.waiter_count() >= 1).await;

        waker.abort();
        let _ = waker.await;

        // The waiter must be released with Interrupted, not hang.
        let waiter = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("waiter must be released when the waker is cancelled");
        let outcome = waiter.expect("waiter task must not panic");
        assert!(matches!(outcome, Err(WakeError::Interrupted)));
        assert_eq!(node.phase(), Phase::Sleeping);
    }

    async fn wait_until(predicate: impl Fn() -> bool) {
        for _ in 0..400 {
            if predicate() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("condition was not reached in time");
    }
}
