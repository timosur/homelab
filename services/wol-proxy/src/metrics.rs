//! Prometheus metrics for wake activity and node phase.
//!
//! All helpers are no-ops until [`init`] has run, so unit tests (and the
//! `agent`, which never wakes from its own config) can call the wake path
//! without registering metrics.

use std::sync::OnceLock;

use prometheus::{GaugeVec, IntCounterVec};

static WAKE_ATTEMPTS: OnceLock<IntCounterVec> = OnceLock::new();
static WAKE_FAILURES: OnceLock<IntCounterVec> = OnceLock::new();
static WAKE_SUCCESS: OnceLock<IntCounterVec> = OnceLock::new();
static NODE_PHASE: OnceLock<GaugeVec> = OnceLock::new();

/// Register the metric families with the default registry (call once).
pub fn init() {
    WAKE_ATTEMPTS.get_or_init(|| {
        prometheus::register_int_counter_vec!(
            "wol_proxy_wake_attempts_total",
            "Wake attempts by node and method.",
            &["node", "method"]
        )
        .expect("valid wake counter descriptor")
    });
    WAKE_FAILURES.get_or_init(|| {
        prometheus::register_int_counter_vec!(
            "wol_proxy_wake_failures_total",
            "Failed wake attempts by node and method.",
            &["node", "method"]
        )
        .expect("valid wake failure descriptor")
    });
    WAKE_SUCCESS.get_or_init(|| {
        prometheus::register_int_counter_vec!(
            "wol_proxy_wake_success_total",
            "Successful wakes by node.",
            &["node"]
        )
        .expect("valid wake success descriptor")
    });
    NODE_PHASE.get_or_init(|| {
        prometheus::register_gauge_vec!(
            "wol_proxy_node_phase",
            "Node phase: 0 sleeping, 1 waking, 2 ready.",
            &["node"]
        )
        .expect("valid phase gauge descriptor")
    });
}

/// One wake-method attempt for a node.
pub fn record_attempt(node: &str, method: &str) {
    if let Some(counter) = WAKE_ATTEMPTS.get() {
        counter.with_label_values(&[node, method]).inc();
    }
}

/// One failed wake-method attempt for a node.
pub fn record_failure(node: &str, method: &str) {
    if let Some(counter) = WAKE_FAILURES.get() {
        counter.with_label_values(&[node, method]).inc();
    }
}

/// A node's wake chain succeeded (packets sent; readiness is tracked by the
/// phase gauge).
pub fn record_success(node: &str) {
    if let Some(counter) = WAKE_SUCCESS.get() {
        counter.with_label_values(&[node]).inc();
    }
}

/// Update the phase gauge: 0 sleeping, 1 waking, 2 ready.
pub fn set_phase(node: &str, phase: u8) {
    if let Some(gauge) = NODE_PHASE.get() {
        gauge.with_label_values(&[node]).set(f64::from(phase));
    }
}