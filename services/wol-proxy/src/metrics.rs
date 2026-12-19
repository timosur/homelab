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

struct State {
    /// The registry owns the registered metric clones; kept for rendering.
    registry: Registry,
    attempts: Family<NodeMethod, Counter>,
    failures: Family<NodeMethod, Counter>,
    success: Family<Node, Counter>,
    phase: Family<Node, Gauge>,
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
        State {
            registry,
            attempts,
            failures,
            success,
            phase,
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

/// Render all registered metrics in the Open Metrics text exposition format.
pub fn render() -> Result<String, std::fmt::Error> {
    let mut buffer = String::new();
    if let Some(state) = state() {
        encode(&mut buffer, &state.registry)?;
    }
    Ok(buffer)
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
        let body = render().unwrap();
        assert!(
            body.contains("wol_proxy_wake_attempts_total"),
            "{body}"
        );
        assert!(
            body.contains("wol_proxy_wake_failures_total"),
            "{body}"
        );
        assert!(
            body.contains("wol_proxy_wake_success_total"),
            "{body}"
        );
        assert!(body.contains("wol_proxy_node_phase"), "{body}");
        assert!(body.contains(r#"node="desktop""#), "{body}");
    }

    #[test]
    fn helpers_are_no_ops_before_init() {
        // A fresh process would have no state; in the test binary another
        // test may have initialised it, so only assert render never fails.
        assert!(render().is_ok());
    }
}