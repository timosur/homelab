//! Activity tracking for wakeable nodes.
//!
//! The HTTP trigger records every proxied request against the node it wakes:
//! the number of in-flight requests and the time of the last observed
//! activity. Streaming responses stay counted as active until their body
//! finishes. A later coordinator stage reads this interface to decide when a
//! node is idle enough to sleep; the trait keeps that consumer decoupled from
//! the HTTP implementation.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Interface the coordinator (later stage) and the HTTP trigger share.
/// Some methods are only consumed by the coordinator stage and the tests;
/// they are part of the interface contract now.
#[allow(dead_code)]
pub trait ActivityTracker: Send + Sync {
    /// A request for `node` started; it counts as active from now on.
    fn request_started(&self, node: &str);
    /// A request for `node` finished (response fully written).
    fn request_finished(&self, node: &str);
    /// Record activity for `node` (touch without a request lifecycle).
    fn touch(&self, node: &str);
    /// In-flight requests for `node`.
    fn active_requests(&self, node: &str) -> u64;
    /// Time of the last activity for `node`, if any was recorded.
    fn last_activity(&self, node: &str) -> Option<SystemTime>;
    /// Seconds since the last activity for `node`; `f64::INFINITY` when the
    /// node was never active.
    fn idle_seconds(&self, node: &str) -> f64;
}

#[derive(Default)]
struct NodeActivity {
    active: u64,
    last: Option<SystemTime>,
    /// From when on new activity must be published at once (`None`: now).
    publish_due: Option<SystemTime>,
}

/// In-memory tracker used while every replica tracks its own traffic.
#[derive(Default)]
pub struct InMemoryActivity {
    nodes: Mutex<HashMap<String, NodeActivity>>,
    publish: tokio::sync::Notify,
}

fn now() -> SystemTime {
    SystemTime::now()
}

#[allow(dead_code)] // consumed by the coordinator stage and tests
fn idle_since(last: Option<SystemTime>) -> f64 {
    match last {
        Some(last) => now()
            .duration_since(last)
            .map(|age| age.as_secs_f64())
            .unwrap_or(f64::INFINITY),
        None => f64::INFINITY,
    }
}

impl InMemoryActivity {
    pub fn new() -> InMemoryActivity {
        InMemoryActivity::default()
    }

    /// In-flight requests and last activity of every node seen so far.
    pub fn snapshot(&self) -> BTreeMap<String, (u64, Option<SystemTime>)> {
        let nodes = self.nodes.lock().unwrap_or_else(|err| err.into_inner());
        nodes
            .iter()
            .map(|(node, entry)| (node.clone(), (entry.active, entry.last)))
            .collect()
    }

    /// Resolves when activity must be published before the next heartbeat.
    /// Bursts coalesce into one wake-up.
    pub async fn publish_needed(&self) {
        self.publish.notified().await;
    }

    /// The other replicas know of activity on `node` at `last`; newer activity
    /// may wait for the heartbeat until `last` is `max_age` old.
    pub fn published(&self, node: &str, last: SystemTime, max_age: Duration) {
        let mut nodes = self.nodes.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(entry) = nodes.get_mut(node) {
            entry.publish_due = Some(last + max_age);
        }
    }

    fn record(&self, entry: &mut NodeActivity) {
        let now = now();
        entry.last = Some(now);
        if entry.publish_due.is_none_or(|due| now >= due) {
            self.publish.notify_one();
        }
    }
}

impl ActivityTracker for InMemoryActivity {
    fn request_started(&self, node: &str) {
        let mut nodes = self.nodes.lock().unwrap_or_else(|err| err.into_inner());
        let entry = nodes.entry(node.to_string()).or_default();
        entry.active += 1;
        if entry.active == 1 {
            self.publish.notify_one();
        }
        self.record(entry);
    }

    fn request_finished(&self, node: &str) {
        let mut nodes = self.nodes.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(entry) = nodes.get_mut(node) {
            entry.active = entry.active.saturating_sub(1);
            self.record(entry);
        }
    }

    fn touch(&self, node: &str) {
        let mut nodes = self.nodes.lock().unwrap_or_else(|err| err.into_inner());
        self.record(nodes.entry(node.to_string()).or_default());
    }

    fn active_requests(&self, node: &str) -> u64 {
        let nodes = self.nodes.lock().unwrap_or_else(|err| err.into_inner());
        nodes.get(node).map_or(0, |entry| entry.active)
    }

    fn last_activity(&self, node: &str) -> Option<SystemTime> {
        let nodes = self.nodes.lock().unwrap_or_else(|err| err.into_inner());
        nodes.get(node).and_then(|entry| entry.last)
    }

    fn idle_seconds(&self, node: &str) -> f64 {
        let nodes = self.nodes.lock().unwrap_or_else(|err| err.into_inner());
        idle_since(nodes.get(node).and_then(|entry| entry.last))
    }
}

/// Unix timestamp (seconds) of a tracked activity, for status output.
#[allow(dead_code)] // consumed by the coordinator stage
pub fn unix_seconds(time: Option<SystemTime>) -> Option<u64> {
    time.map(|time| {
        time.duration_since(UNIX_EPOCH)
            .map_or(0, |age| age.as_secs())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_in_flight_requests_until_they_finish() {
        let tracker = InMemoryActivity::new();
        assert_eq!(tracker.active_requests("desktop"), 0);
        assert_eq!(tracker.idle_seconds("desktop"), f64::INFINITY);

        tracker.request_started("desktop");
        tracker.request_started("desktop");
        assert_eq!(tracker.active_requests("desktop"), 2);
        assert!(tracker.last_activity("desktop").is_some());

        tracker.request_finished("desktop");
        assert_eq!(tracker.active_requests("desktop"), 1);
        tracker.request_finished("desktop");
        assert_eq!(tracker.active_requests("desktop"), 0);
        // Finishing more times than started never goes negative.
        tracker.request_finished("desktop");
        assert_eq!(tracker.active_requests("desktop"), 0);
    }

    #[test]
    fn touch_updates_last_activity_without_affecting_counts() {
        let tracker = InMemoryActivity::new();
        tracker.touch("desktop");
        assert!(tracker.last_activity("desktop").is_some());
        assert_eq!(tracker.active_requests("desktop"), 0);
        assert!(tracker.idle_seconds("desktop") < 5.0);
    }

    #[test]
    fn nodes_are_tracked_independently() {
        let tracker = InMemoryActivity::new();
        tracker.request_started("desktop");
        assert_eq!(tracker.active_requests("desktop"), 1);
        assert_eq!(tracker.active_requests("media"), 0);
    }
}
