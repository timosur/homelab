//! The sleep coordinator: the leader fences, wakes and suspends the nodes that
//! have a `sleep` section, each on its own (port of `coordinator.py`).
//!
//! A node is *accepting* once its power guard accepted the current epoch and
//! its kubelet renewed the node Lease afterwards: from then on no older suspend
//! request can hit it. Only an accepting, idle node is suspended, and the epoch
//! that authorized the suspend is retired before the node is used again.
//!
//! Everything runs in one task per process and is dropped when the leadership
//! ends. That may happen at any await point: whatever is left in the ConfigMap
//! is safe, because a node found `suspending` gets a new epoch and a new fence
//! first, and a node found `releasing` stays blocked for an operator.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::future::{select_all, BoxFuture};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior};

use crate::activity::{ActivityTracker, InMemoryActivity};
use crate::cluster::{DemandSource, NodeObserver};
use crate::interlock::{Claimed, Interlock, InterlockError, NodePhase, NodeState};
use crate::metrics;
use crate::node::{Node, Phase};
use crate::power_guard::{PowerGuard, PowerOp};
use crate::workspace::ReleaseError;

const TICK: Duration = Duration::from_secs(5);
/// The shortest pause between two wakes of one node.
const WAKE_INTERVAL: Duration = Duration::from_secs(15);
/// How long Kubernetes may call a node ready after its suspend: a guard that
/// does not answer is expected until then.
const SUSPEND_SETTLE: Duration = Duration::from_secs(60);

/// The scheduling gate of the pods that run on the admission group.
/// Implementations bound every call.
pub trait GateRelease: Send + Sync + 'static {
    /// Whether the admission that protects the gates is in place.
    fn verify(&self) -> BoxFuture<'_, Result<(), String>>;
    /// Whether a pod waits for its gate.
    fn has_gated(&self) -> BoxFuture<'_, Result<bool, String>>;
    /// [`ReleaseError::Uncertain`] when a gate request may still be in flight.
    fn release<'a>(
        &'a self,
        epoch: u64,
        owner: &'a str,
        anchor: &'a str,
    ) -> BoxFuture<'a, Result<(), ReleaseError>>;
}

/// The nodes that must all accept before the gate opens. The first one carries
/// the `releasing` phase.
pub struct AdmissionGroup {
    pub nodes: Vec<String>,
    pub gate: Arc<dyn GateRelease>,
}

/// One node with a `sleep` section.
pub struct SleepNode {
    pub node: Node,
    pub kubernetes_node: String,
    pub idle_after: Duration,
    pub guard: Arc<dyn PowerGuard>,
}

pub struct Coordinator {
    pub interlock: Arc<Interlock>,
    pub activity: Arc<InMemoryActivity>,
    pub observer: Arc<dyn NodeObserver>,
    pub demand: Arc<dyn DemandSource>,
    /// At least one.
    pub nodes: Vec<SleepNode>,
    pub admission: Option<AdmissionGroup>,
}

impl Coordinator {
    /// Coordinate whenever this process is the leader, until the election ends.
    pub async fn run(self, mut leader: watch::Receiver<bool>) {
        while leader.wait_for(|leader| *leader).await.is_ok() {
            let current = leader.clone();
            let changed = tokio::select! {
                // First, so that a lost leadership stops the term at once.
                biased;
                changed = leader.changed() => changed,
                () = self.term(current) => {
                    tracing::warn!(
                        "the interlock ownership was lost; waiting for a new leadership"
                    );
                    // Claiming again now would steal it back.
                    leader.changed().await
                }
            };
            for node in &self.nodes {
                metrics::set_accepting(node.node.name(), false);
            }
            if changed.is_err() {
                return;
            }
        }
    }

    /// One leadership; returns when the interlock ownership is lost.
    async fn term(&self, leader: watch::Receiver<bool>) {
        self.interlock.resign();
        let names: Vec<String> = self
            .nodes
            .iter()
            .map(|node| node.node.name().to_string())
            .collect();
        // The takeover covers all nodes at once and precedes every refresh.
        loop {
            match self.interlock.claim(&names).await {
                Ok(_) => break,
                Err(InterlockError::Lost) => return,
                Err(err) => tracing::warn!(error = %err, "cannot claim the interlock"),
            }
            tokio::time::sleep(TICK).await;
        }
        let term = Term {
            coordinator: self,
            leader,
            names,
            accepting: StdMutex::default(),
            gate_lock: tokio::sync::Mutex::new(()),
        };
        // Each node has its own loop, so a slow or dead one delays no other. A
        // loop ends only with the ownership, in the same poll that found it
        // gone: no other loop can claim again in between.
        select_all(term.coordinator.nodes.iter().map(|node| {
            let worker = Worker {
                term: &term,
                node,
                fenced: None,
                lease: None,
                last_wake: None,
                suspended: None,
                needs_retire: true,
                release_settled: false,
                pod_rejected: None,
                last_error: None,
            };
            Box::pin(worker.run())
        }))
        .await;
    }
}

/// What the nodes share during one leadership.
struct Term<'a> {
    coordinator: &'a Coordinator,
    leader: watch::Receiver<bool>,
    names: Vec<String>,
    accepting: StdMutex<BTreeSet<String>>,
    /// Held during a gate release and during a suspend of a group node: they
    /// exclude each other.
    gate_lock: tokio::sync::Mutex<()>,
}

struct Worker<'a> {
    term: &'a Term<'a>,
    node: &'a SleepNode,
    /// The epoch the guard accepted.
    fenced: Option<u64>,
    /// The node Lease as of the fence.
    lease: Option<String>,
    last_wake: Option<Instant>,
    /// When the guard last confirmed a suspend, until the next fence.
    suspended: Option<Instant>,
    /// The epoch of a `suspending` phase may have authorized a suspend request:
    /// retire it before anything else. True at first, because an earlier
    /// leadership may have been cut off in the middle.
    needs_retire: bool,
    /// No gate request is in flight: a `releasing` phase of ours is a leftover.
    release_settled: bool,
    /// Why the last release left the gate of a single pod closed.
    pod_rejected: Option<String>,
    last_error: Option<String>,
}

impl<'a> Worker<'a> {
    async fn run(mut self) {
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let result = self.tick().await;
            if let Err(err) = &result {
                // An unknown outcome never authorizes a release or a suspend.
                self.forget();
                if *err == InterlockError::Lost {
                    return;
                }
            }
            let error = result.err().map(|err| err.to_string());
            if error != self.last_error {
                match &error {
                    Some(error) => {
                        tracing::warn!(node = %self.name(), %error, "cannot coordinate the node")
                    }
                    None => tracing::info!(node = %self.name(), "coordinating the node again"),
                }
                self.last_error = error;
            }
        }
    }

    async fn tick(&mut self) -> Result<(), InterlockError> {
        let all = self.term.coordinator;
        let interlock = &all.interlock;
        let name = self.name();
        let claimed = interlock.claim(&self.term.names).await?;
        let mut state = claimed.nodes[name];

        if state.phase == NodePhase::Releasing {
            if !self.release_settled {
                return Err(InterlockError::Busy(format!(
                    "the outcome of a gate release is unknown; when no request is in flight \
                     anymore, set the phase in node.{name} to idle"
                )));
            }
            interlock
                .transition(name, NodePhase::Releasing, NodePhase::Idle)
                .await?;
            state.phase = NodePhase::Idle;
        }
        if self.needs_retire && state.phase == NodePhase::Suspending {
            state.epoch = interlock.retire_epoch(name).await?;
        }
        self.needs_retire = false;

        self.verify_gate().await?;
        let demand = self.demand().await?;
        // A session that began while the node was being suspended waits on a
        // sleeping node, and its trigger wakes only once.
        let wanted = demand || interlock.in_use(&claimed, name);
        if !self.ready().await? {
            self.forget();
            if wanted {
                self.wake(true);
            }
            return Ok(());
        }

        if self.fenced != Some(state.epoch) {
            self.forget();
            self.check_leader()?;
            if let Err(err) = self.power(PowerOp::Fence, state.epoch, &claimed).await {
                // Kubernetes notices a sleeping node late.
                if wanted {
                    self.wake(false);
                }
                if self
                    .suspended
                    .is_some_and(|at| at.elapsed() < SUSPEND_SETTLE)
                {
                    tracing::debug!(node = %name, error = %err, "the suspended node does not answer");
                    return Ok(());
                }
                return Err(err);
            }
            self.suspended = None;
            self.lease = Some(self.lease_revision().await?);
            self.fenced = Some(state.epoch);
            return Ok(());
        }

        if !self.accepts(name) {
            if self.lease == Some(self.lease_revision().await?) {
                return Ok(());
            }
            if !self.ready().await? {
                self.forget();
                return Ok(());
            }
            if state.phase == NodePhase::Suspending {
                interlock
                    .transition(name, NodePhase::Suspending, NodePhase::Idle)
                    .await?;
                state.phase = NodePhase::Idle;
            }
            // Whoever woke the node gets the whole idle time to use it.
            all.activity.touch(name);
            self.set_accepting(true);
            tracing::info!(node = %name, epoch = state.epoch, "the node is up and fenced");
        }
        if state.phase != NodePhase::Idle {
            return Err(InterlockError::Invalid(format!(
                "{name} is {:?} while it accepts",
                state.phase
            )));
        }

        if self.release_gate(state, &claimed).await? || demand {
            return Ok(());
        }
        if interlock.node_idle(name, self.node.idle_after).await? {
            self.suspend(&claimed).await?;
        }
        Ok(())
    }

    /// Suspend an idle node, unless it is needed after all.
    async fn suspend(&mut self, claimed: &Claimed) -> Result<(), InterlockError> {
        let interlock = &self.term.coordinator.interlock;
        let name = self.name();
        let idle_after = self.node.idle_after;
        let _exclusive = match self.group() {
            Some(group) => {
                let Ok(lock) = self.term.gate_lock.try_lock() else {
                    return Ok(());
                };
                // Read under the lock: a release that ended just now, or under
                // an earlier leader, may still bind pods to any of the nodes.
                let nodes = interlock.claim(&self.term.names).await?.nodes;
                if nodes
                    .get(&group.nodes[0])
                    .is_some_and(|state| state.phase == NodePhase::Releasing)
                {
                    tracing::debug!(node = %name, "a gate release of the group is unresolved");
                    return Ok(());
                }
                Some(lock)
            }
            None => None,
        };
        self.set_accepting(false);
        self.needs_retire = true;
        let state = match interlock.begin_suspend(name, idle_after).await {
            Ok(state) => state,
            Err(InterlockError::Busy(reason)) => {
                tracing::debug!(node = %name, %reason, "not suspending the node");
                self.set_accepting(true);
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        self.verify_gate().await?;
        // This also re-reads the ownership.
        if self.demand().await? || !interlock.node_idle(name, idle_after).await? {
            interlock
                .transition(name, NodePhase::Suspending, NodePhase::Idle)
                .await?;
            self.needs_retire = false;
            self.set_accepting(true);
            return Ok(());
        }

        self.check_leader()?;
        tracing::info!(node = %name, epoch = state.epoch, "suspending the idle node");
        let result = self.power(PowerOp::Suspend, state.epoch, claimed).await;
        self.forget();
        // The triggers must send a wake packet again.
        self.node.node.mark_asleep();
        match result {
            Ok(()) => {
                self.suspended = Some(Instant::now());
                metrics::record_suspend(name);
            }
            Err(err) => tracing::warn!(
                node = %name,
                error = %err,
                "the suspend is not confirmed; the node may still go to sleep"
            ),
        }
        // Also after an error: the request may still be on its way, and must
        // be stale by the time the node is used again.
        interlock.retire_epoch(name).await?;
        self.needs_retire = false;
        Ok(())
    }

    /// Open the gate when this node carries it, all nodes of the group accept
    /// and a pod waits. Returns whether a release was attempted.
    async fn release_gate(
        &mut self,
        state: NodeState,
        claimed: &Claimed,
    ) -> Result<bool, InterlockError> {
        let interlock = &self.term.coordinator.interlock;
        let name = self.name();
        let Some(group) = self.group().filter(|group| group.nodes[0] == name) else {
            return Ok(false);
        };
        let Ok(_exclusive) = self.term.gate_lock.try_lock() else {
            return Ok(false);
        };
        if !group.nodes.iter().all(|node| self.accepts(node))
            || !group
                .gate
                .has_gated()
                .await
                .map_err(InterlockError::Unavailable)?
        {
            return Ok(false);
        }
        self.check_leader()?;
        self.release_settled = true;
        interlock
            .transition(name, NodePhase::Idle, NodePhase::Releasing)
            .await?;
        self.check_leader()?;
        self.release_settled = false;
        let result = group
            .gate
            .release(state.epoch, &claimed.owner, &claimed.anchor)
            .await;
        if let Err(ReleaseError::Uncertain(reason)) = result {
            tracing::error!(
                node = %name,
                error = %reason,
                "the outcome of the gate release is unknown; the node stays blocked until an \
                 operator sets the phase in its interlock key to idle"
            );
            return Err(InterlockError::Unavailable(reason));
        }
        self.release_settled = true;
        interlock
            .transition(name, NodePhase::Releasing, NodePhase::Idle)
            .await?;
        if let Err(ReleaseError::Rejected(reason)) = result {
            return Err(InterlockError::Invalid(format!(
                "the gate release was rejected: {reason}"
            )));
        }
        // Says nothing about the nodes: like after `Busy`, they stay fenced.
        let pod_rejected = match result {
            Err(ReleaseError::PodRejected(reason)) => Some(reason),
            _ => None,
        };
        if self.pod_rejected != pod_rejected {
            if let Some(reason) = &pod_rejected {
                tracing::warn!(node = %name, %reason, "the gate of a pod stays closed");
            }
            self.pod_rejected = pod_rejected;
        }
        Ok(true)
    }

    fn name(&self) -> &'a str {
        self.node.node.name()
    }

    /// The admission group, when this node belongs to it.
    fn group(&self) -> Option<&'a AdmissionGroup> {
        self.term
            .coordinator
            .admission
            .as_ref()
            .filter(|group| group.nodes.iter().any(|node| node == self.name()))
    }

    async fn verify_gate(&self) -> Result<(), InterlockError> {
        match self.group() {
            Some(group) => group
                .gate
                .verify()
                .await
                .map_err(InterlockError::Unavailable),
            None => Ok(()),
        }
    }

    /// Whether something needs the node; that restarts its idle time.
    async fn demand(&self) -> Result<bool, InterlockError> {
        let all = self.term.coordinator;
        let demand = all
            .demand
            .demand(self.name())
            .await
            .map_err(InterlockError::Unavailable)?;
        if demand {
            all.activity.touch(self.name());
        }
        Ok(demand)
    }

    async fn ready(&self) -> Result<bool, InterlockError> {
        self.term
            .coordinator
            .observer
            .node_ready(&self.node.kubernetes_node)
            .await
            .map_err(InterlockError::Unavailable)
    }

    async fn lease_revision(&self) -> Result<String, InterlockError> {
        self.term
            .coordinator
            .observer
            .lease_revision(&self.node.kubernetes_node)
            .await
            .map_err(InterlockError::Unavailable)
    }

    async fn power(
        &self,
        op: PowerOp,
        epoch: u64,
        claimed: &Claimed,
    ) -> Result<(), InterlockError> {
        self.node
            .guard
            .call(op, epoch, &claimed.owner, &claimed.anchor)
            .await
            .map_err(|err| InterlockError::Unavailable(format!("{op:?}: {err}")))
    }

    /// The last look before something that cannot be taken back.
    fn check_leader(&self) -> Result<(), InterlockError> {
        if *self.term.leader.borrow() {
            Ok(())
        } else {
            Err(InterlockError::Lost)
        }
    }

    /// Wake the node in the background. `down`: Kubernetes confirms that it is
    /// down, whatever its own readiness checks said last.
    fn wake(&mut self, down: bool) {
        let node = self.node.node.clone();
        if node.phase() == Phase::Waking
            || self
                .last_wake
                .is_some_and(|last| last.elapsed() < WAKE_INTERVAL)
        {
            return;
        }
        self.last_wake = Some(Instant::now());
        if down {
            node.mark_asleep();
        }
        tokio::spawn(async move {
            if let Err(err) = node.wake().await {
                tracing::warn!(node = %node.name(), error = %err, "cannot wake the node");
            }
        });
    }

    /// Start over with a new fence.
    fn forget(&mut self) {
        self.set_accepting(false);
        self.fenced = None;
        self.lease = None;
    }

    fn accepts(&self, node: &str) -> bool {
        self.lock_accepting().contains(node)
    }

    fn set_accepting(&self, accepting: bool) {
        let name = self.name();
        if accepting {
            self.lock_accepting().insert(name.to_string());
        } else {
            self.lock_accepting().remove(name);
        }
        metrics::set_accepting(name, accepting);
    }

    fn lock_accepting(&self) -> std::sync::MutexGuard<'a, BTreeSet<String>> {
        self.term
            .accepting
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }
}

#[cfg(test)]
mod tests {
    // Ports tests/test_coordinator.py to per-node coordination. The clock is
    // paused, but idle times use the system clock: `idle_after` is either zero
    // or an hour, and activity comes from other replicas' entries.
    use super::*;
    use crate::config::NodeConfig;
    use crate::gate::SessionGate;
    use crate::interlock::tests::FakeConfigMapApi;
    use crate::interlock::{ConfigMapApi, InterlockGate, InterlockSettings};
    use crate::power_guard::PowerGuardError;
    use crate::workspace::testing::*;
    use crate::workspace::{ApiError, KubeApi, SandboxGate, RELEASE_TOKEN};
    use futures_util::FutureExt;
    use serde_json::{json, Value};
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::OnceLock;

    const HOUR: Duration = Duration::from_secs(3600);
    const OTHER_OWNER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    type Reply<T, E> = StdMutex<Box<dyn FnMut() -> Result<T, E> + Send>>;

    fn reply<T, E>(f: impl FnMut() -> Result<T, E> + Send + 'static) -> Reply<T, E> {
        StdMutex::new(Box::new(f))
    }

    /// One machine: its Kubernetes view, its demand, its guard and its wakes.
    struct Machine {
        name: &'static str,
        ready: AtomicBool,
        /// The kubelet renews its Lease on every read, unless stopped.
        renews: AtomicBool,
        lease: AtomicUsize,
        demand: Reply<bool, String>,
        guard_calls: StdMutex<Vec<(PowerOp, u64)>>,
        fence: Reply<(), PowerGuardError>,
        suspend: Reply<(), PowerGuardError>,
        /// These calls reach the guard and never return.
        hang: StdMutex<Option<PowerOp>>,
        wakes: AtomicUsize,
    }

    impl Machine {
        fn new(name: &'static str) -> Arc<Machine> {
            Arc::new(Machine {
                name,
                ready: AtomicBool::new(true),
                renews: AtomicBool::new(true),
                lease: AtomicUsize::new(0),
                demand: reply(|| Ok(false)),
                guard_calls: StdMutex::default(),
                fence: reply(|| Ok(())),
                suspend: reply(|| Ok(())),
                hang: StdMutex::new(None),
                wakes: AtomicUsize::new(0),
            })
        }

        fn on_demand(&self, f: impl FnMut() -> Result<bool, String> + Send + 'static) {
            *self.demand.lock().unwrap() = Box::new(f);
        }

        fn on_suspend(&self, f: impl FnMut() -> Result<(), PowerGuardError> + Send + 'static) {
            *self.suspend.lock().unwrap() = Box::new(f);
        }

        fn on_fence(&self, f: impl FnMut() -> Result<(), PowerGuardError> + Send + 'static) {
            *self.fence.lock().unwrap() = Box::new(f);
        }

        fn hang(&self, op: Option<PowerOp>) {
            *self.hang.lock().unwrap() = op;
        }

        fn guard_calls(&self) -> Vec<(PowerOp, u64)> {
            self.guard_calls.lock().unwrap().clone()
        }

        fn suspends(&self) -> usize {
            self.guard_calls()
                .iter()
                .filter(|(op, _)| *op == PowerOp::Suspend)
                .count()
        }

        fn wakes(&self) -> usize {
            self.wakes.load(Ordering::SeqCst)
        }

        fn node(self: &Arc<Self>) -> Node {
            let machine = Arc::clone(self);
            Node::with_fns(
                NodeConfig {
                    name: self.name.to_string(),
                    mac: "02:00:00:00:00:01".to_string(),
                    broadcast: None,
                    kubernetes_node: None,
                    wake: Vec::new(),
                    ready: None,
                    wake_timeout_seconds: 30,
                    ready_poll_seconds: 1,
                    sleep: None,
                },
                move |_| {
                    machine.wakes.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async { Ok(()) })
                },
                |_| Box::pin(async { true }),
            )
        }
    }

    impl PowerGuard for Machine {
        fn call(
            &self,
            op: PowerOp,
            epoch: u64,
            _owner: &str,
            _anchor: &str,
        ) -> BoxFuture<'static, Result<(), PowerGuardError>> {
            self.guard_calls.lock().unwrap().push((op, epoch));
            if *self.hang.lock().unwrap() == Some(op) {
                return Box::pin(std::future::pending());
            }
            let result = match op {
                PowerOp::Fence => (self.fence.lock().unwrap())(),
                PowerOp::Suspend => (self.suspend.lock().unwrap())(),
            };
            Box::pin(async { result })
        }
    }

    struct Cluster(Vec<Arc<Machine>>);

    impl Cluster {
        fn machine(&self, name: &str) -> &Machine {
            self.0.iter().find(|machine| machine.name == name).unwrap()
        }
    }

    impl Cluster {
        /// Kubernetes calls the nodes differently than the configuration.
        fn kubernetes(&self, node: &str) -> &Machine {
            self.machine(node.strip_prefix("k8s-").unwrap())
        }
    }

    impl NodeObserver for Cluster {
        fn node_ready(&self, node: &str) -> BoxFuture<'static, Result<bool, String>> {
            let ready = self.kubernetes(node).ready.load(Ordering::SeqCst);
            Box::pin(async move { Ok(ready) })
        }

        fn lease_revision(&self, node: &str) -> BoxFuture<'static, Result<String, String>> {
            let machine = self.kubernetes(node);
            if machine.renews.load(Ordering::SeqCst) {
                machine.lease.fetch_add(1, Ordering::SeqCst);
            }
            let revision = machine.lease.load(Ordering::SeqCst).to_string();
            Box::pin(async move { Ok(revision) })
        }
    }

    impl DemandSource for Cluster {
        fn demand(&self, node: &str) -> BoxFuture<'static, Result<bool, String>> {
            let demand = (self.machine(node).demand.lock().unwrap())();
            Box::pin(async move { demand })
        }
    }

    struct FakeGate {
        verify: Reply<(), String>,
        gated: AtomicBool,
        results: StdMutex<VecDeque<Result<(), ReleaseError>>>,
        releases: AtomicUsize,
        hang: AtomicBool,
    }

    impl FakeGate {
        fn new(results: impl IntoIterator<Item = Result<(), ReleaseError>>) -> Arc<FakeGate> {
            Arc::new(FakeGate {
                verify: reply(|| Ok(())),
                gated: AtomicBool::new(true),
                results: StdMutex::new(results.into_iter().collect()),
                releases: AtomicUsize::new(0),
                hang: AtomicBool::new(false),
            })
        }

        fn releases(&self) -> usize {
            self.releases.load(Ordering::SeqCst)
        }
    }

    impl GateRelease for FakeGate {
        fn verify(&self) -> BoxFuture<'static, Result<(), String>> {
            let result = (self.verify.lock().unwrap())();
            Box::pin(async { result })
        }

        fn has_gated(&self) -> BoxFuture<'static, Result<bool, String>> {
            let gated = self.gated.load(Ordering::SeqCst);
            Box::pin(async move { Ok(gated) })
        }

        fn release(
            &self,
            _epoch: u64,
            _owner: &str,
            _anchor: &str,
        ) -> BoxFuture<'static, Result<(), ReleaseError>> {
            self.releases.fetch_add(1, Ordering::SeqCst);
            if self.hang.load(Ordering::SeqCst) {
                return Box::pin(std::future::pending());
            }
            let result = self.results.lock().unwrap().pop_front().unwrap_or(Ok(()));
            Box::pin(async { result })
        }
    }

    fn interlock(
        api: &Arc<FakeConfigMapApi>,
        pod: &str,
    ) -> (Arc<Interlock>, Arc<InMemoryActivity>) {
        let activity = Arc::new(InMemoryActivity::new());
        let settings = InterlockSettings {
            heartbeat_interval: Duration::from_secs(10),
            entry_ttl: Duration::from_secs(45),
        };
        let interlock = Interlock::new(
            Arc::clone(api) as _,
            pod.to_string(),
            settings,
            Arc::clone(&activity),
        );
        (Arc::new(interlock), activity)
    }

    /// One running coordinator process.
    struct Process {
        leader: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
        activity: Arc<InMemoryActivity>,
        nodes: Vec<Node>,
    }

    impl Process {
        fn start(
            api: &Arc<FakeConfigMapApi>,
            machines: &[Arc<Machine>],
            idle_after: Duration,
            gate: Option<Arc<dyn GateRelease>>,
        ) -> Process {
            let (interlock, activity) = interlock(api, "pod-a");
            let nodes: Vec<Node> = machines.iter().map(|machine| machine.node()).collect();
            let cluster = Arc::new(Cluster(machines.to_vec()));
            let coordinator = Coordinator {
                interlock,
                activity: Arc::clone(&activity),
                observer: Arc::clone(&cluster) as _,
                demand: cluster,
                nodes: machines
                    .iter()
                    .zip(&nodes)
                    .map(|(machine, node)| SleepNode {
                        node: node.clone(),
                        kubernetes_node: format!("k8s-{}", machine.name),
                        idle_after,
                        guard: Arc::clone(machine) as _,
                    })
                    .collect(),
                admission: gate.map(|gate| AdmissionGroup {
                    nodes: machines.iter().map(|m| m.name.to_string()).collect(),
                    gate,
                }),
            };
            let (leader, receiver) = watch::channel(true);
            Process {
                leader,
                task: tokio::spawn(coordinator.run(receiver)),
                activity,
                nodes,
            }
        }

        async fn lead(&self, leader: bool) {
            self.leader.send_replace(leader);
            settle().await;
        }
    }

    /// Let everything run that is due now.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    async fn ticks(count: u32) {
        tokio::time::sleep(TICK * count).await;
    }

    fn state(api: &FakeConfigMapApi, node: &str) -> NodeState {
        serde_json::from_str(&api.data()[&format!("node.{node}")]).unwrap()
    }

    fn suspending(epoch: u64) -> NodeState {
        NodeState {
            epoch,
            phase: NodePhase::Suspending,
        }
    }

    fn idle(epoch: u64) -> NodeState {
        NodeState {
            epoch,
            phase: NodePhase::Idle,
        }
    }

    /// Another replica reports an open session on both machines.
    fn add_sessions(api: &FakeConfigMapApi) {
        let heartbeat = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let entry = format!(r#"{{"counts":{{"desktop":1,"gpu":1}},"heartbeat":{heartbeat}}}"#);
        api.edit(|data| {
            data.insert("activity.pod-b".to_string(), entry);
        });
    }

    fn setup() -> (Arc<FakeConfigMapApi>, Arc<Machine>) {
        (Arc::default(), Machine::new("desktop"))
    }

    use PowerOp::{Fence, Suspend};

    #[tokio::test(start_paused = true)]
    async fn an_idle_node_is_fenced_then_suspended_and_its_epoch_retired() {
        let (api, desktop) = setup();
        let process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
        process.nodes[0].wake().await.unwrap();
        settle().await;
        assert_eq!(desktop.guard_calls(), [(Fence, 1)]);
        ticks(1).await;
        assert_eq!(desktop.guard_calls(), [(Fence, 1), (Suspend, 1)]);
        assert_eq!(state(&api, "desktop"), suspending(2));
        // The triggers wake it again.
        assert_eq!(process.nodes[0].phase(), Phase::Sleeping);
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_accepts_only_after_the_fence_and_a_later_lease_renewal() {
        let (api, desktop) = setup();
        desktop.renews.store(false, Ordering::SeqCst);
        // A leftover of an earlier leader.
        api.seed(BTreeMap::from([(
            "node.desktop".to_string(),
            r#"{"epoch":7,"phase":"suspending"}"#.to_string(),
        )]));
        let process = Process::start(&api, &[Arc::clone(&desktop)], HOUR, None);
        ticks(5).await;
        // The takeover and the retirement each raised the epoch.
        assert_eq!(desktop.guard_calls(), [(Fence, 9)]);
        assert_eq!(state(&api, "desktop"), suspending(9));
        assert_eq!(process.activity.last_activity("desktop"), None);
        desktop.renews.store(true, Ordering::SeqCst);
        ticks(1).await;
        assert_eq!(state(&api, "desktop"), idle(9));
        // Accepting restarts the idle time: a wake is never undone at once.
        assert!(process.activity.last_activity("desktop").is_some());
        ticks(5).await;
        assert_eq!(desktop.guard_calls(), [(Fence, 9)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_fence_never_accepts() {
        let (api, desktop) = setup();
        desktop.on_fence(|| Err(PowerGuardError::TimedOut));
        let _process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
        ticks(5).await;
        assert!(desktop.guard_calls().len() >= 5);
        assert_eq!(desktop.suspends(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn losing_the_leadership_during_a_suspend_is_recovered_by_the_next_leader() {
        for same_process in [true, false] {
            let (api, desktop) = setup();
            let first = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
            desktop.hang(Some(Suspend));
            ticks(2).await;
            assert_eq!(desktop.guard_calls(), [(Fence, 1), (Suspend, 1)]);
            first.lead(false).await;
            // The call was dropped; nothing more happens without the lease.
            desktop.hang(None);
            ticks(5).await;
            assert_eq!(desktop.guard_calls().len(), 2);
            assert_eq!(state(&api, "desktop"), suspending(1));

            // The request may still arrive: the next fence needs a new epoch.
            let second = if same_process {
                first.lead(true).await;
                first
            } else {
                Process::start(&api, &[Arc::clone(&desktop)], HOUR, None)
            };
            settle().await;
            let (op, epoch) = desktop.guard_calls()[2];
            assert_eq!(op, Fence);
            assert!(epoch > 1, "the suspend epoch was fenced again");
            second.task.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_ownership_is_not_claimed_back_before_a_new_leadership() {
        let (api, desktop) = setup();
        let gpu = Machine::new("gpu");
        let machines = [Arc::clone(&desktop), Arc::clone(&gpu)];
        let process = Process::start(&api, &machines, HOUR, None);
        ticks(2).await;
        api.edit(|data| {
            data.insert("owner".to_string(), OTHER_OWNER.to_string());
        });
        ticks(5).await;
        assert_eq!(api.data()["owner"], OTHER_OWNER);
        assert_eq!(desktop.guard_calls().len(), 1);
        assert_eq!(gpu.guard_calls().len(), 1);
        process.lead(false).await;
        assert_eq!(api.data()["owner"], OTHER_OWNER);
        process.lead(true).await;
        assert_ne!(api.data()["owner"], OTHER_OWNER);
        assert_eq!(desktop.guard_calls().last(), Some(&(Fence, 2)));
        assert_eq!(gpu.guard_calls().last(), Some(&(Fence, 2)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_leader_that_comes_back_after_another_one_takes_over_again() {
        let (api, desktop) = setup();
        let process = Process::start(&api, &[Arc::clone(&desktop)], HOUR, None);
        ticks(2).await;
        process.lead(false).await;
        api.edit(|data| {
            data.insert("owner".to_string(), OTHER_OWNER.to_string());
        });
        process.lead(true).await;
        assert_eq!(desktop.guard_calls(), [(Fence, 1), (Fence, 2)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_takeover_by_another_process_during_a_suspend_check_stops_the_suspend() {
        let (api, desktop) = setup();
        let (edited, mut calls) = (Arc::clone(&api), 0);
        desktop.on_demand(move || {
            calls += 1;
            // The re-check right before the suspend call.
            if calls == 3 {
                edited.edit(|data| {
                    data.insert("owner".to_string(), OTHER_OWNER.to_string());
                });
            }
            Ok(false)
        });
        let _process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
        ticks(5).await;
        assert_eq!(state(&api, "desktop"), suspending(1));
        assert_eq!(desktop.guard_calls(), [(Fence, 1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_on_another_replica_prevents_the_suspend() {
        let (api, desktop) = setup();
        let (other, _) = interlock(&api, "pod-b");
        let gate = InterlockGate::new(other);
        let claim = gate.acquire("desktop").await.unwrap();
        let _process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
        ticks(5).await;
        assert_eq!(desktop.suspends(), 0);
        assert_eq!(state(&api, "desktop"), idle(1));
        gate.release(claim).await.unwrap();
        ticks(1).await;
        assert_eq!(desktop.suspends(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn need_that_appears_after_begin_suspend_returns_the_node_to_idle() {
        for session in [true, false] {
            let (api, desktop) = setup();
            let (edited, mut calls) = (Arc::clone(&api), 0);
            desktop.on_demand(move || {
                calls += 1;
                if calls < 3 {
                    return Ok(false);
                }
                if calls == 3 {
                    assert_eq!(state(&edited, "desktop"), suspending(1));
                }
                if session {
                    add_sessions(&edited);
                }
                Ok(!session)
            });
            let process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
            ticks(3).await;
            // Still fenced and accepting: no second fence was needed.
            assert_eq!(desktop.guard_calls(), [(Fence, 1)], "session: {session}");
            assert_eq!(state(&api, "desktop"), idle(1));
            process.task.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_suspend_still_retires_the_epoch() {
        let (api, desktop) = setup();
        desktop.on_suspend(|| Err(PowerGuardError::TimedOut));
        let _process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
        ticks(1).await;
        settle().await;
        assert_eq!(desktop.guard_calls(), [(Fence, 1), (Suspend, 1)]);
        assert_eq!(state(&api, "desktop"), suspending(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_retirement_is_retried_before_the_next_fence() {
        let (api, desktop) = setup();
        let failing = Arc::clone(&api);
        desktop.on_suspend(move || {
            // The retirement and the next two ticks fail.
            failing.fail_gets(3);
            Ok(())
        });
        let _process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
        ticks(3).await;
        settle().await;
        assert_eq!(state(&api, "desktop"), suspending(1));
        assert_eq!(desktop.guard_calls(), [(Fence, 1), (Suspend, 1)]);
        ticks(1).await;
        assert_eq!(desktop.guard_calls()[2..], [(Fence, 2)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dead_node_does_not_delay_another() {
        let (api, desktop) = setup();
        let gpu = Machine::new("gpu");
        desktop.hang(Some(Fence));
        let machines = [Arc::clone(&desktop), Arc::clone(&gpu)];
        let _process = Process::start(&api, &machines, Duration::ZERO, None);
        ticks(1).await;
        settle().await;
        assert_eq!(desktop.guard_calls(), [(Fence, 1)]);
        assert_eq!(gpu.guard_calls(), [(Fence, 1), (Suspend, 1)]);
        assert_eq!(state(&api, "gpu"), suspending(2));
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_demand_never_suspends() {
        let (api, desktop) = setup();
        desktop.on_demand(|| Err("no answer".to_string()));
        let process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
        ticks(5).await;
        assert_eq!(desktop.guard_calls(), []);
        process.task.abort();

        // Unknown at the last check: the node starts over with a new epoch.
        let (api, desktop) = setup();
        let mut calls = 0;
        desktop.on_demand(move || {
            calls += 1;
            match calls {
                3 => Err("no answer".to_string()),
                4.. => Ok(true),
                _ => Ok(false),
            }
        });
        let _process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
        ticks(5).await;
        assert_eq!(desktop.guard_calls(), [(Fence, 1), (Fence, 2)]);
        assert_eq!(state(&api, "desktop"), idle(2));
    }

    #[tokio::test(start_paused = true)]
    async fn demand_wakes_a_sleeping_node_at_most_every_15_seconds() {
        let (api, desktop) = setup();
        desktop.ready.store(false, Ordering::SeqCst);
        let process = Process::start(&api, &[Arc::clone(&desktop)], HOUR, None);
        ticks(3).await;
        assert_eq!(desktop.wakes(), 0, "nothing needs the node");
        desktop.on_demand(|| Ok(true));
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert_eq!(desktop.wakes(), 4);
        assert_eq!(desktop.guard_calls(), []);
        process.task.abort();

        // Kubernetes still calls the node Ready, but its guard is gone.
        let (api, desktop) = setup();
        desktop.on_demand(|| Ok(true));
        desktop.on_fence(|| Err(PowerGuardError::TimedOut));
        let _process = Process::start(&api, &[Arc::clone(&desktop)], HOUR, None);
        settle().await;
        assert_eq!(desktop.wakes(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_begins_during_the_suspend_call_wakes_the_node() {
        let (api, desktop) = setup();
        let (edited, machine) = (Arc::clone(&api), Arc::downgrade(&desktop));
        desktop.on_suspend(move || {
            add_sessions(&edited);
            let machine = machine.upgrade().unwrap();
            machine.ready.store(false, Ordering::SeqCst);
            Ok(())
        });
        let _process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
        ticks(3).await;
        assert_eq!(desktop.suspends(), 1);
        assert!(desktop.wakes() > 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_local_request_wakes_the_node_but_an_unreadable_entry_does_not() {
        let (api, desktop) = setup();
        desktop.ready.store(false, Ordering::SeqCst);
        api.seed(BTreeMap::from([(
            "activity.pod-b".to_string(),
            "{".to_string(),
        )]));
        let process = Process::start(&api, &[Arc::clone(&desktop)], HOUR, None);
        ticks(5).await;
        assert_eq!(desktop.wakes(), 0);
        process.activity.request_started("desktop");
        ticks(1).await;
        assert_eq!(desktop.wakes(), 1);
    }

    thread_local! {
        /// What this test logged: each test runs on its own thread.
        static LOG: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    struct ThreadLog;

    impl std::io::Write for ThreadLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            LOG.with_borrow_mut(|log| log.write(bytes))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreachable_guard_is_reported_only_after_a_suspend_has_settled() {
        // Global: a logger of one thread misses lines that the threads of
        // other tests reached first.
        tracing_subscriber::fmt().with_writer(|| ThreadLog).init();
        let warned = || {
            let log = LOG.with_borrow(|log| String::from_utf8(log.clone()).unwrap());
            log.contains("cannot coordinate the node")
        };
        let (api, desktop) = setup();
        let machine = Arc::downgrade(&desktop);
        desktop.on_suspend(move || {
            // Asleep, but Kubernetes still calls it ready.
            let machine = machine.upgrade().unwrap();
            machine.on_fence(|| Err(PowerGuardError::TimedOut));
            Ok(())
        });
        let _process = Process::start(&api, &[Arc::clone(&desktop)], Duration::ZERO, None);
        ticks(10).await;
        assert_eq!(desktop.suspends(), 1);
        assert!(desktop.guard_calls().len() > 3);
        assert!(!warned());
        ticks(5).await;
        assert!(warned());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_fence_does_not_mark_a_healthy_node_asleep() {
        let (api, desktop) = setup();
        desktop.on_demand(|| Ok(true));
        desktop.on_fence(|| Err(PowerGuardError::Failed("suspend is unresolved".into())));
        let process = Process::start(&api, &[Arc::clone(&desktop)], HOUR, None);
        process.nodes[0].wake().await.unwrap();
        ticks(12).await;
        assert_eq!(desktop.wakes(), 1);
        assert_eq!(process.nodes[0].phase(), Phase::Ready);
    }

    #[tokio::test(start_paused = true)]
    async fn a_gate_opens_once_all_nodes_of_the_group_accept() {
        let (api, desktop) = setup();
        let gpu = Machine::new("gpu");
        gpu.renews.store(false, Ordering::SeqCst);
        let gate = FakeGate::new([Err(ReleaseError::Busy), Ok(())]);
        let machines = [Arc::clone(&desktop), Arc::clone(&gpu)];
        let _process = Process::start(&api, &machines, HOUR, Some(gate.clone()));
        ticks(4).await;
        assert_eq!(gate.releases(), 0);
        gpu.renews.store(true, Ordering::SeqCst);
        ticks(2).await;
        settle().await;
        // Busy leaves the node accepting and is retried on the next tick.
        assert!(gate.releases() >= 2);
        assert_eq!(state(&api, "desktop"), idle(1));
        assert_eq!(desktop.guard_calls(), [(Fence, 1)]);
        gate.gated.store(false, Ordering::SeqCst);
        let releases = gate.releases();
        ticks(3).await;
        assert_eq!(gate.releases(), releases);
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejected_release_starts_over_and_an_uncertain_one_blocks_the_node() {
        let (api, desktop) = setup();
        let gate = FakeGate::new([
            Err(ReleaseError::Rejected("403".to_string())),
            Err(ReleaseError::Uncertain("timeout".to_string())),
        ]);
        let machines = [Arc::clone(&desktop)];
        let process = Process::start(&api, &machines, Duration::ZERO, Some(gate.clone()));
        ticks(1).await;
        settle().await;
        assert_eq!(gate.releases(), 1);
        assert_eq!(state(&api, "desktop"), idle(1));
        ticks(1).await;
        assert_eq!(desktop.guard_calls(), [(Fence, 1), (Fence, 1)]);
        ticks(5).await;
        assert_eq!(gate.releases(), 2);
        assert_eq!(state(&api, "desktop").phase, NodePhase::Releasing);
        // A new leadership does not unblock it either.
        process.lead(false).await;
        process.lead(true).await;
        ticks(3).await;
        assert_eq!(state(&api, "desktop").phase, NodePhase::Releasing);
        assert_eq!(desktop.guard_calls().len(), 2);
        // The operator does.
        gate.gated.store(false, Ordering::SeqCst);
        api.edit(|data| {
            data.insert(
                "node.desktop".to_string(),
                r#"{"epoch":1,"phase":"idle"}"#.to_string(),
            );
        });
        ticks(1).await;
        assert_eq!(desktop.guard_calls()[2], (Fence, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_single_rejected_pod_does_not_cost_the_fence() {
        let (api, desktop) = setup();
        let rejected = || Err(ReleaseError::PodRejected("run-1: no claim".to_string()));
        let gate = FakeGate::new([rejected(), rejected(), Ok(())]);
        let machines = [Arc::clone(&desktop)];
        let _process = Process::start(&api, &machines, Duration::ZERO, Some(gate.clone()));
        ticks(3).await;
        settle().await;
        assert_eq!(gate.releases(), 3);
        assert_eq!(state(&api, "desktop"), idle(1));
        assert_eq!(desktop.guard_calls(), [(Fence, 1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_known_release_outcome_survives_a_failed_phase_write() {
        let (api, desktop) = setup();
        let gate = FakeGate::new([]);
        let failing = Arc::clone(&api);
        // Fails the phase write that precedes the release.
        let mut calls = 0;
        *gate.verify.lock().unwrap() = Box::new(move || {
            calls += 1;
            if calls == 2 {
                failing.fail_replaces(100);
            }
            Ok(())
        });
        let machines = [Arc::clone(&desktop)];
        let _process = Process::start(&api, &machines, HOUR, Some(gate.clone()));
        ticks(2).await;
        assert_eq!(gate.releases(), 0, "the phase write comes first");
        api.fail_replaces(0);
        // The write landed although the response was lost.
        api.edit(|data| {
            data.insert(
                "node.desktop".to_string(),
                r#"{"epoch":1,"phase":"releasing"}"#.to_string(),
            );
        });
        ticks(3).await;
        assert!(gate.releases() > 0);
        assert_eq!(state(&api, "desktop"), idle(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_admission_stops_its_group_and_only_its_group() {
        let (api, desktop) = setup();
        let gate = FakeGate::new([]);
        gate.gated.store(false, Ordering::SeqCst);
        *gate.verify.lock().unwrap() = Box::new(|| Err("no webhook".to_string()));
        let machines = [Arc::clone(&desktop)];
        let process = Process::start(&api, &machines, Duration::ZERO, Some(gate.clone()));
        ticks(3).await;
        assert_eq!(desktop.guard_calls(), []);
        process.task.abort();

        // It disappears between begin_suspend and the suspend call.
        let (api, desktop) = setup();
        let mut calls = 0;
        *gate.verify.lock().unwrap() = Box::new(move || {
            calls += 1;
            if calls < 3 {
                Ok(())
            } else {
                Err("no webhook".to_string())
            }
        });
        let machines = [Arc::clone(&desktop)];
        let _process = Process::start(&api, &machines, Duration::ZERO, Some(gate.clone()));
        ticks(3).await;
        assert_eq!(desktop.guard_calls(), [(Fence, 1)]);
        assert_eq!(state(&api, "desktop").phase, NodePhase::Suspending);
    }

    #[tokio::test(start_paused = true)]
    async fn no_node_of_the_group_is_suspended_during_a_release() {
        let (api, desktop) = setup();
        let gpu = Machine::new("gpu");
        let gate = FakeGate::new([]);
        gate.hang.store(true, Ordering::SeqCst);
        api.seed(BTreeMap::new());
        add_sessions(&api);
        let machines = [Arc::clone(&desktop), Arc::clone(&gpu)];
        let process = Process::start(&api, &machines, Duration::ZERO, Some(gate.clone()));
        ticks(3).await;
        assert_eq!(gate.releases(), 1);
        // The sessions end while the release runs.
        api.edit(|data| {
            data.remove("activity.pod-b");
        });
        ticks(5).await;
        assert_eq!(gpu.suspends(), 0);
        // Cut off in the middle: the outcome is unknown.
        process.lead(false).await;
        assert_eq!(state(&api, "desktop").phase, NodePhase::Releasing);
    }

    /// The API server of the sandbox pod: a patch that removes the gate must
    /// pass the admission webhook, which any replica may serve.
    struct ApiServer {
        kube: FakeKube,
        interlock: Arc<FakeConfigMapApi>,
        webhook: OnceLock<SandboxGate>,
        accepted: StdMutex<Vec<String>>,
        this: std::sync::Weak<ApiServer>,
    }

    impl ApiServer {
        fn webhook(&self) -> &SandboxGate {
            self.webhook.get().unwrap()
        }
    }

    impl KubeApi for ApiServer {
        fn get(&self, path: &str) -> BoxFuture<'static, Result<Value, ApiError>> {
            self.kube.get(path)
        }

        fn patch(&self, _: &str, patch: Value) -> BoxFuture<'static, Result<(), ApiError>> {
            let server = self.this.upgrade().unwrap();
            Box::pin(async move {
                let with_token = |token: &str| {
                    let mut pod = released(&fixtures().0);
                    pod["metadata"]["annotations"][RELEASE_TOKEN] = json!(token);
                    pod
                };
                let token = patch[3]["value"][RELEASE_TOKEN].as_str().unwrap();
                // Every other token is refused, even while the release runs.
                let (epoch, rest) = token.split_once(':').unwrap();
                let (owner, anchor) = rest.split_once(':').unwrap();
                let next = epoch.parse::<u64>().unwrap() + 1;
                for other in [
                    format!("{next}:{rest}"),
                    format!("{epoch}:{OTHER_OWNER}:{anchor}"),
                    format!("{epoch}:{owner}:other"),
                ] {
                    let verdict = server.webhook().can_release(&with_token(&other)).await;
                    assert_eq!(verdict, Ok(false), "{other}");
                }
                let pod = with_token(token);
                if server.webhook().can_release(&pod).await != Ok(true) {
                    return Err(ApiError::Status(403, "denied".to_string()));
                }
                assert_eq!(
                    state(&server.interlock, "desktop").phase,
                    NodePhase::Releasing
                );
                server.accepted.lock().unwrap().push(token.to_string());
                server.kube.set_pod(&pod);
                Ok(())
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_gated_pod_wakes_its_nodes_and_is_released_with_the_token_of_the_gate_node() {
        let (api, desktop) = setup();
        let gpu = Machine::new("gpu");
        // The epochs differ, so only the one of the gate node fits.
        api.seed(BTreeMap::from(
            [
                ("workspace_records", "{}"),
                ("node.desktop", r#"{"epoch":4,"phase":"idle"}"#),
                ("node.gpu", r#"{"epoch":8,"phase":"idle"}"#),
            ]
            .map(|(key, value)| (key.to_string(), value.to_string())),
        ));
        let server = Arc::new_cyclic(|this| ApiServer {
            kube: FakeKube::default(),
            interlock: Arc::clone(&api),
            webhook: OnceLock::new(),
            accepted: StdMutex::default(),
            this: this.clone(),
        });
        let sandbox = || {
            let kubernetes = kubernetes_nodes(&settings());
            SandboxGate::new(server.clone(), api.clone(), settings(), kubernetes).unwrap()
        };
        assert!(server.webhook.set(sandbox()).is_ok());
        set_admission(&server.kube);
        let (pod, claim) = fixtures();
        server.kube.set(CLAIM, claim);
        server.kube.set_pod(&pod);
        let accepted = || server.accepted.lock().unwrap().clone();

        let machines = [Arc::clone(&desktop), Arc::clone(&gpu)];
        for machine in &machines {
            machine.ready.store(false, Ordering::SeqCst);
            machine.renews.store(false, Ordering::SeqCst);
            // The pods rule of the namespace.
            machine.on_demand(|| Ok(true));
        }
        let gate = Arc::new(sandbox());
        let process = Process::start(&api, &machines, HOUR, Some(gate));
        settle().await;
        for machine in &machines {
            assert_eq!(machine.wakes(), 1);
            assert_eq!(machine.guard_calls(), []);
            machine.ready.store(true, Ordering::SeqCst);
        }
        ticks(3).await;
        assert_eq!(desktop.guard_calls(), [(Fence, 5)]);
        assert_eq!(gpu.guard_calls(), [(Fence, 9)]);
        desktop.renews.store(true, Ordering::SeqCst);
        ticks(3).await;
        assert_eq!(accepted(), [""; 0], "the other node does not accept yet");
        gpu.renews.store(true, Ordering::SeqCst);
        ticks(3).await;

        let owner = api.data()["owner"].clone();
        let anchor = api.get().await.unwrap().unwrap().metadata.uid.unwrap();
        assert_eq!(accepted(), [format!("5:{owner}:{anchor}")]);
        assert_eq!(state(&api, "desktop"), idle(5));
        // The reservation lets the scheduler bind the pod, and the token is
        // worthless once the release is over.
        let webhook = server.webhook();
        assert_eq!(webhook.can_bind("run-df-1-1", "pod-uid").await, Ok(true));
        let pod = server
            .kube
            .get(&format!("{PODS}/run-df-1-1"))
            .await
            .unwrap();
        assert_eq!(webhook.can_release(&pod).await, Ok(false));
        assert_eq!(desktop.suspends() + gpu.suspends(), 0);
        process.task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_that_takes_too_long_stops_between_two_gates() {
        let start = Instant::now();
        let harness = harness();
        // More reservations than fit into the time limit.
        *harness.store.write_delay.lock().unwrap() = Duration::from_millis(4500);
        let pods: Vec<Value> = (1..=20)
            .map(|number| {
                let (mut pod, mut claim) = fixtures();
                let task = format!("task-df-{number}");
                pod["metadata"]["name"] = json!(format!("run-{number}"));
                claim["metadata"]["name"] = json!(task);
                for object in [&mut pod, &mut claim] {
                    object["metadata"]["labels"]["dark-factory.io/task-key"] =
                        json!(format!("DF-{number}"));
                }
                pod["spec"]["volumes"][0]["persistentVolumeClaim"]["claimName"] = json!(task);
                harness.kube.set(&CLAIM.replace("task-df-1", &task), claim);
                pod
            })
            .collect();
        harness.kube.set(FACTORY_PODS, json!({"items": pods}));
        let result = GateRelease::release(&*harness.gate, 3, "coordinator", "anchor").await;
        assert!(
            matches!(result, Err(ReleaseError::Rejected(_))),
            "{result:?}"
        );
        assert_eq!(start.elapsed(), Duration::from_secs(60));
        assert_eq!(harness.kube.patches.lock().unwrap().len(), 13);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unresolved_release_keeps_the_whole_group_awake() {
        let (api, desktop) = setup();
        let gpu = Machine::new("gpu");
        let gate = FakeGate::new([Err(ReleaseError::Uncertain("timeout".to_string()))]);
        api.seed(BTreeMap::new());
        add_sessions(&api);
        let machines = [Arc::clone(&desktop), Arc::clone(&gpu)];
        let process = Process::start(&api, &machines, Duration::ZERO, Some(gate.clone()));
        ticks(3).await;
        assert_eq!(gate.releases(), 1);
        assert_eq!(state(&api, "desktop").phase, NodePhase::Releasing);
        api.edit(|data| {
            data.remove("activity.pod-b");
        });
        ticks(5).await;
        assert_eq!(gpu.suspends(), 0);
        // Also under the next leader.
        process.lead(false).await;
        process.lead(true).await;
        ticks(5).await;
        assert_eq!(gpu.suspends(), 0);
        // The operator resolves it.
        gate.gated.store(false, Ordering::SeqCst);
        api.edit(|data| {
            data.insert(
                "node.desktop".to_string(),
                r#"{"epoch":1,"phase":"idle"}"#.to_string(),
            );
        });
        ticks(3).await;
        assert!(gpu.suspends() > 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_fence_is_newer_than_every_epoch_of_a_python_interlude() {
        let (api, desktop) = setup();
        api.seed(BTreeMap::from([
            (
                "node.desktop".to_string(),
                r#"{"epoch":5,"phase":"idle"}"#.to_string(),
            ),
            ("epoch".to_string(), "20".to_string()),
            ("owner".to_string(), OTHER_OWNER.to_string()),
            ("phase".to_string(), "idle".to_string()),
        ]));
        let _process = Process::start(&api, &[Arc::clone(&desktop)], HOUR, None);
        ticks(3).await;
        assert_eq!(desktop.guard_calls(), [(Fence, 21)]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_coordinator_ends_with_the_election() {
        let (api, desktop) = setup();
        let process = Process::start(&api, &[desktop], HOUR, None);
        ticks(1).await;
        drop(process.leader);
        settle().await;
        assert!(process.task.now_or_never().unwrap().is_ok());
    }
}
