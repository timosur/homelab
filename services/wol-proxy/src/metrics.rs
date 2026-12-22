//! Prometheus metrics for wake activity and node phase.
//!
//! Uses the `prometheus-client` (Open Metrics) library. All helpers are
//! no-ops until [`init`] has run, so unit tests — and the `agent`, which
//! never wakes from its own configuration — can exercise the wake path
//! without registering metrics.

use std::sync::OnceLock;

use prometheus_client::encoding::{text::encode, EncodeLabelSet};
use prometheus_client::metrics::{counter::Counter, family::Family, gauge::Gauge};
use prometheus_client::registry::Registry;

/// Labels for the per-method wake counters.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct NodeMethod {
    node: String,
    method: String,
}

/// Labels for the per-node success counter and phase gauge.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct Node {
    node: String,
}

/// Labels for the per-trigger TCP metrics (`listen` is the configured bind
/// address of the trigger).
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TcpTrigger {
    listen: String,
}

struct State {
    /// The registry owns the registered metric clones; kept for rendering.
    registry: Registry,
    attempts: Family<NodeMethod, Counter>,
    failures: Family<NodeMethod, Counter>,
    success: Family<Node, Counter>,
    phase: Family<Node, Gauge>,
    accepting: Family<Node, Gauge>,
    suspends: Family<Node, Counter>,
    tcp_active: Family<TcpTrigger, Gauge>,
    tcp_accepted: Family<TcpTrigger, Counter>,
    tcp_rejected: Family<TcpTrigger, Counter>,
    tcp_wake_timeouts: Family<TcpTrigger, Counter>,
    tcp_bytes: Family<TcpTrigger, Counter>,
    tcp_idle_releases: Family<TcpTrigger, Counter>,
    tcp_reacquire_failures: Family<TcpTrigger, Counter>,
    tcp_release_retries: Family<TcpTrigger, Counter>,
    tcp_release_queue_depth: Family<TcpTrigger, Gauge>,
}

static STATE: OnceLock<State> = OnceLock::new();

/// Register the metric families (call once at startup).
pub fn init() {
    STATE.get_or_init(|| {
        let mut registry = Registry::default();
        let attempts = Family::<NodeMethod, Counter>::default();
        let failures = Family::<NodeMethod, Counter>::default();
        let success = Family::<Node, Counter>::default();
        let phase = Family::<Node, Gauge>::default();
        // Counter families get the `_total` sample suffix automatically
        // (Open Metrics convention), so they are registered without it.
        registry.register(
            "wol_proxy_wake_attempts",
            "Wake attempts by node and method.",
            attempts.clone(),
        );
        registry.register(
            "wol_proxy_wake_failures",
            "Failed wake attempts by node and method.",
            failures.clone(),
        );
        registry.register(
            "wol_proxy_wake_success",
            "Successful wakes by node.",
            success.clone(),
        );
        registry.register(
            "wol_proxy_node_phase",
            "Node phase: 0 sleeping, 1 waking, 2 ready.",
            phase.clone(),
        );
        let accepting = Family::<Node, Gauge>::default();
        let suspends = Family::<Node, Counter>::default();
        registry.register(
            "wol_proxy_coordinator_accepting",
            "Whether this process coordinates the node and it is up and fenced: 0 or 1.",
            accepting.clone(),
        );
        registry.register(
            "wol_proxy_coordinator_suspends",
            "Suspends the power guard of the node confirmed.",
            suspends.clone(),
        );
        let tcp_active = Family::<TcpTrigger, Gauge>::default();
        let tcp_accepted = Family::<TcpTrigger, Counter>::default();
        let tcp_rejected = Family::<TcpTrigger, Counter>::default();
        let tcp_wake_timeouts = Family::<TcpTrigger, Counter>::default();
        let tcp_bytes = Family::<TcpTrigger, Counter>::default();
        let tcp_idle_releases = Family::<TcpTrigger, Counter>::default();
        let tcp_reacquire_failures = Family::<TcpTrigger, Counter>::default();
        let tcp_release_retries = Family::<TcpTrigger, Counter>::default();
        let tcp_release_queue_depth = Family::<TcpTrigger, Gauge>::default();
        registry.register(
            "wol_proxy_tcp_active_sessions",
            "TCP trigger sessions currently open.",
            tcp_active.clone(),
        );
        registry.register(
            "wol_proxy_tcp_accepted",
            "TCP trigger connections accepted.",
            tcp_accepted.clone(),
        );
        registry.register(
            "wol_proxy_tcp_rejected",
            "TCP trigger connections rejected (banner written).",
            tcp_rejected.clone(),
        );
        registry.register(
            "wol_proxy_tcp_wake_timeouts",
            "TCP trigger sessions rejected after the wake timeout.",
            tcp_wake_timeouts.clone(),
        );
        registry.register(
            "wol_proxy_tcp_bytes_forwarded",
            "TCP trigger bytes forwarded in both directions (counted after a successful write).",
            tcp_bytes.clone(),
        );
        registry.register(
            "wol_proxy_tcp_idle_releases",
            "TCP trigger claims released because the session went idle.",
            tcp_idle_releases.clone(),
        );
        registry.register(
            "wol_proxy_tcp_reacquire_failures",
            "TCP trigger bytes not forwarded because the claim re-acquire failed.",
            tcp_reacquire_failures.clone(),
        );
        registry.register(
            "wol_proxy_tcp_release_retries",
            "TCP trigger claim releases retried after a failure or timeout.",
            tcp_release_retries.clone(),
        );
        registry.register(
            "wol_proxy_tcp_release_queue_depth",
            "TCP trigger claims queued for a release retry.",
            tcp_release_queue_depth.clone(),
        );
        State {
            registry,
            attempts,
            failures,
            success,
            phase,
            accepting,
            suspends,
            tcp_active,
            tcp_accepted,
            tcp_rejected,
            tcp_wake_timeouts,
            tcp_bytes,
            tcp_idle_releases,
            tcp_reacquire_failures,
            tcp_release_retries,
            tcp_release_queue_depth,
        }
    });
}

fn state() -> Option<&'static State> {
    STATE.get()
}

/// One wake-method attempt for a node.
pub fn record_attempt(node: &str, method: &str) {
    if let Some(state) = state() {
        let labels = NodeMethod {
            node: node.to_string(),
            method: method.to_string(),
        };
        state.attempts.get_or_create(&labels).inc();
    }
}

/// One failed wake-method attempt for a node.
pub fn record_failure(node: &str, method: &str) {
    if let Some(state) = state() {
        let labels = NodeMethod {
            node: node.to_string(),
            method: method.to_string(),
        };
        state.failures.get_or_create(&labels).inc();
    }
}

/// A node's wake chain succeeded (packets sent; readiness is tracked by the
/// phase gauge).
pub fn record_success(node: &str) {
    if let Some(state) = state() {
        let labels = Node {
            node: node.to_string(),
        };
        state.success.get_or_create(&labels).inc();
    }
}

/// Update the phase gauge: 0 sleeping, 1 waking, 2 ready.
pub fn set_phase(node: &str, phase: u8) {
    if let Some(state) = state() {
        let labels = Node {
            node: node.to_string(),
        };
        state.phase.get_or_create(&labels).set(i64::from(phase));
    }
}

/// Update the coordinator gauge of a node.
pub fn set_accepting(node: &str, accepting: bool) {
    if let Some(state) = state() {
        let labels = Node {
            node: node.to_string(),
        };
        state
            .accepting
            .get_or_create(&labels)
            .set(i64::from(accepting));
    }
}

/// The coordinator suspended a node.
pub fn record_suspend(node: &str) {
    if let Some(state) = state() {
        let labels = Node {
            node: node.to_string(),
        };
        state.suspends.get_or_create(&labels).inc();
    }
}

/// A handle to the TCP trigger metrics of one listener, so the session code
/// does not build label sets on every event. Every method is a no-op until
/// [`init`] has run.
#[derive(Clone)]
pub struct TcpMetricsHandle {
    listen: String,
}

impl TcpMetricsHandle {
    pub fn new(listen: &str) -> TcpMetricsHandle {
        TcpMetricsHandle {
            listen: listen.to_string(),
        }
    }

    fn labels(&self) -> Option<TcpTrigger> {
        state().map(|_| TcpTrigger {
            listen: self.listen.clone(),
        })
    }

    /// A TCP session started.
    pub fn session_open(&self) {
        if let (Some(state), Some(labels)) = (state(), self.labels()) {
            state.tcp_active.get_or_create(&labels).inc();
        }
    }

    /// A TCP session ended.
    pub fn session_close(&self) {
        if let (Some(state), Some(labels)) = (state(), self.labels()) {
            state.tcp_active.get_or_create(&labels).dec();
        }
    }

    /// A TCP connection was accepted.
    pub fn accepted(&self) {
        if let (Some(state), Some(labels)) = (state(), self.labels()) {
            state.tcp_accepted.get_or_create(&labels).inc();
        }
    }

    /// A TCP connection was rejected (banner written, close follows).
    pub fn rejected(&self) {
        if let (Some(state), Some(labels)) = (state(), self.labels()) {
            state.tcp_rejected.get_or_create(&labels).inc();
        }
    }

    /// A TCP session was rejected after the wake timeout.
    pub fn wake_timeout(&self) {
        if let (Some(state), Some(labels)) = (state(), self.labels()) {
            state.tcp_wake_timeouts.get_or_create(&labels).inc();
        }
    }

    /// Bytes forwarded in either direction, counted only after the write
    /// succeeded (a failed write forwards nothing).
    pub fn bytes(&self, count: u64) {
        if let (Some(state), Some(labels)) = (state(), self.labels()) {
            state.tcp_bytes.get_or_create(&labels).inc_by(count);
        }
    }

    /// A session's claim was released because it went idle.
    pub fn idle_release(&self) {
        if let (Some(state), Some(labels)) = (state(), self.labels()) {
            state.tcp_idle_releases.get_or_create(&labels).inc();
        }
    }

    /// A forwarded byte could not re-acquire the claim (after an idle
    /// release); the session ends without forwarding it.
    pub fn reacquire_failed(&self) {
        if let (Some(state), Some(labels)) = (state(), self.labels()) {
            state.tcp_reacquire_failures.get_or_create(&labels).inc();
        }
    }

    /// A claim release failed or timed out and was queued for a retry.
    pub fn release_retry(&self) {
        if let (Some(state), Some(labels)) = (state(), self.labels()) {
            state.tcp_release_retries.get_or_create(&labels).inc();
        }
    }

    /// The number of claims currently queued for a release retry.
    pub fn set_release_queue_depth(&self, depth: usize) {
        if let (Some(state), Some(labels)) = (state(), self.labels()) {
            state
                .tcp_release_queue_depth
                .get_or_create(&labels)
                .set(depth as i64);
        }
    }
}

/// Render all registered metrics in the Open Metrics text exposition format.
pub fn render() -> Result<String, std::fmt::Error> {
    let mut buffer = String::new();
    if let Some(state) = state() {
        encode(&mut buffer, &state.registry)?;
    }
    Ok(buffer)
}

/// One rendered TCP metric line of a listener for tests, e.g.
/// `wol_proxy_tcp_accepted{listen="127.0.0.1:0"} 1`; `None` when the family
/// or the label is not registered yet.
#[cfg(test)]
pub fn tcp_metric_line(family: &str, listen: &str) -> Option<String> {
    let mut buffer = String::new();
    encode(&mut buffer, &state()?.registry).ok()?;
    buffer
        .lines()
        .find(|line| {
            !line.starts_with('#') && line.starts_with(&format!("{family}{{listen=\"{listen}\"}}"))
        })
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    // The Python service had no metrics endpoint; /metrics is new in the Rust
    // rewrite per the approved design (wake activity counters and the node
    // phase gauge). These tests assert registration and rendering.
    use super::*;

    #[test]
    fn render_includes_registered_metrics() {
        init();
        record_attempt("desktop", "wol-udp");
        record_failure("desktop", "wol-udp");
        record_success("desktop");
        set_phase("desktop", 2);
        set_accepting("desktop", true);
        record_suspend("desktop");
        let body = render().unwrap();
        assert!(body.contains("wol_proxy_wake_attempts_total"), "{body}");
        assert!(body.contains("wol_proxy_wake_failures_total"), "{body}");
        assert!(body.contains("wol_proxy_wake_success_total"), "{body}");
        assert!(body.contains("wol_proxy_node_phase"), "{body}");
        assert!(body.contains("wol_proxy_coordinator_accepting{"), "{body}");
        assert!(
            body.contains("wol_proxy_coordinator_suspends_total{"),
            "{body}"
        );
        assert!(body.contains(r#"node="desktop""#), "{body}");
    }

    #[test]
    fn tcp_counters_export_with_the_total_suffix() {
        // prometheus-client appends `_total` to counter families (Open
        // Metrics convention); the README lists the exported names.
        init();
        let handle = TcpMetricsHandle::new("127.0.0.1:2222");
        handle.session_open();
        handle.accepted();
        handle.rejected();
        handle.wake_timeout();
        handle.bytes(10);
        handle.idle_release();
        handle.reacquire_failed();
        handle.release_retry();
        handle.set_release_queue_depth(3);
        let body = render().unwrap();
        for name in [
            "wol_proxy_tcp_accepted_total",
            "wol_proxy_tcp_rejected_total",
            "wol_proxy_tcp_wake_timeouts_total",
            "wol_proxy_tcp_bytes_forwarded_total",
            "wol_proxy_tcp_idle_releases_total",
            "wol_proxy_tcp_reacquire_failures_total",
            "wol_proxy_tcp_release_retries_total",
        ] {
            assert!(body.contains(name), "{name} missing from: {body}");
        }
        // The active-session gauge keeps its bare name (no suffix).
        assert!(body.contains("wol_proxy_tcp_active_sessions{"));
        // The release-queue depth gauge is exported with its bare name and
        // the value just set.
        assert!(body.contains("wol_proxy_tcp_release_queue_depth{"));
        assert!(
            body.lines().any(
                |line| line.starts_with("wol_proxy_tcp_release_queue_depth{")
                    && line.ends_with(" 3")
            ),
            "{body}"
        );
    }

    #[test]
    fn helpers_are_no_ops_before_init() {
        // A fresh process would have no state; in the test binary another
        // test may have initialised it, so only assert render never fails.
        assert!(render().is_ok());
    }
}
