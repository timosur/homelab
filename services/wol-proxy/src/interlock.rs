//! The ConfigMap interlock and the [`InterlockGate`] (stage 4).
//!
//! The durable counterpart of the session gate: every replica writes its own
//! key `activity.<POD_NAME>` into the shared ConfigMap `wol-proxy-interlock`
//! (configurable) in `POD_NAMESPACE`. The value is a JSON object with the
//! active session count per node and a heartbeat timestamp (unix epoch
//! milliseconds). Every write is a compare-and-swap on the ConfigMap
//! `resourceVersion`; a conflict (another replica wrote in between) retries
//! with bounded, jittered backoff.
//!
//! Readers ignore entries whose heartbeat is older than the TTL (45 s by
//! default): a replica that died stops refreshing its entry and the cluster
//! stops treating its sessions as active. The entry also carries the in-flight
//! HTTP requests and the last activity per node.
//!
//! The leader keeps its power state in the same ConfigMap: `owner` (random per
//! process), `node.<name>` (epoch and phase of one node) and the legacy
//! `epoch`, the high-water mark of all node epochs. Every leader write
//! re-checks ownership and activity on the state it replaces, so an acquire
//! that lands in between makes the write conflict and the check run again.
//!
//! [`InterlockGate`] implements the [`SessionGate`] contract of `gate.rs`:
//! acquire increments this replica's count for the node and writes the
//! entry, release decrements it (idempotent per claim — the release queue
//! re-offers a failed claim and the retry must not decrement twice), and
//! reconcile rewrites the entry from the live count. Every listener owns its
//! own gate: a reconcile reports one listener's live sessions, so it must not
//! touch the counts of another listener on the same node. An unreachable API
//! fails with [`GateError::Unavailable`]; the gate never silently succeeds.
//!
//! The ConfigMap API is behind the [`ConfigMapApi`] trait with a fake in the
//! tests, so the CAS retry, the TTL expiry, the two-replica behaviour and the
//! failure paths are unit-tested without a cluster.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::{BoxFuture, FutureExt};
use k8s_openapi::api::core::v1::ConfigMap;
use serde::{Deserialize, Serialize};

use crate::activity::InMemoryActivity;
use crate::gate::{jittered_backoff, GateError, SessionClaim, SessionGate};

/// The default ConfigMap name: one interlock per namespace.
pub const DEFAULT_CONFIGMAP_NAME: &str = "wol-proxy-interlock";
/// How often a replica refreshes the heartbeat of its entry.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// How long an entry counts: entries older than the TTL are ignored by
/// readers (a replica that died stops refreshing its heartbeat).
pub const DEFAULT_ENTRY_TTL: Duration = Duration::from_secs(45);
/// The leader prunes activity entries that are at least this old.
const PRUNE_AGE: Duration = Duration::from_secs(24 * 3600);
/// The shortest pause between two prompt activity publishes.
const PUBLISH_SPACING: Duration = Duration::from_secs(1);
const OWNER_KEY: &str = "owner";
const LEGACY_EPOCH_KEY: &str = "epoch";
const LEGACY_PHASE_KEY: &str = "phase";
const NODE_PREFIX: &str = "node.";
const ACTIVITY_PREFIX: &str = "activity.";

/// The interlock timings.
#[derive(Debug, Clone)]
pub struct InterlockSettings {
    /// Heartbeat interval of this replica's entry.
    pub heartbeat_interval: Duration,
    /// TTL of an entry: readers ignore entries older than this.
    pub entry_ttl: Duration,
}

/// One replica's activity entry: the active session count per node and the
/// heartbeat timestamp (unix epoch milliseconds).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActivityEntry {
    /// The active session count per node of this replica.
    pub counts: BTreeMap<String, usize>,
    /// Unix epoch milliseconds of the last write (the heartbeat).
    pub heartbeat: u64,
    /// Unix epoch milliseconds of the last activity per node (absent in
    /// entries of older versions).
    #[serde(rename = "lastActivity", default)]
    pub last_activity: BTreeMap<String, u64>,
}

impl ActivityEntry {
    /// Whether the entry is fresh: its heartbeat is younger than the TTL.
    /// A heartbeat in the future (clock skew) counts as fresh.
    pub fn is_fresh(&self, now: SystemTime, ttl: Duration) -> bool {
        let heartbeat = UNIX_EPOCH + Duration::from_millis(self.heartbeat);
        let Ok(age) = now.duration_since(heartbeat) else {
            return true;
        };
        age < ttl
    }
}

fn unix_millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

fn now_millis() -> u64 {
    unix_millis(SystemTime::now())
}

/// Why a ConfigMap API call failed:
/// - [`Conflict`](ConfigMapApiError::Conflict) is a compare-and-swap conflict
///   (the ConfigMap changed underneath — another replica wrote in between);
///   the caller re-reads and retries.
/// - [`Status`](ConfigMapApiError::Status) is any other HTTP error answer and
///   [`Unavailable`](ConfigMapApiError::Unavailable) no usable answer at all;
///   the gate surfaces both as [`GateError::Unavailable`] — never a silent
///   success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigMapApiError {
    Conflict,
    Status(u16, String),
    Unavailable(String),
}

impl std::fmt::Display for ConfigMapApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigMapApiError::Conflict => {
                write!(f, "the interlock configmap changed underneath us")
            }
            ConfigMapApiError::Status(code, message) => {
                write!(
                    f,
                    "the interlock API answered with status {code}: {message}"
                )
            }
            ConfigMapApiError::Unavailable(reason) => {
                write!(f, "the interlock API is unavailable: {reason}")
            }
        }
    }
}

impl std::error::Error for ConfigMapApiError {}

/// The ConfigMap API surface the interlock needs, behind a trait so the
/// CAS-retry, TTL and two-replica logic is unit-tested with a fake and needs
/// no cluster.
pub trait ConfigMapApi: Send + Sync + 'static {
    /// Read the ConfigMap (`None` when it does not exist).
    fn get(&self) -> BoxFuture<'static, Result<Option<ConfigMap>, ConfigMapApiError>>;
    /// Create the ConfigMap with `data`; fails with [`Conflict`] when it
    /// already exists (another replica won the race).
    fn create(
        &self,
        data: BTreeMap<String, String>,
    ) -> BoxFuture<'static, Result<(), ConfigMapApiError>>;
    /// Replace the ConfigMap with an edited copy of what [`get`] returned (so
    /// labels and annotations survive), only when its `resourceVersion` still
    /// matches; fails with [`Conflict`] when it changed underneath.
    fn replace(&self, configmap: ConfigMap) -> BoxFuture<'static, Result<(), ConfigMapApiError>>;
}

/// How many times a conflicting write retries before it gives up (the bound:
/// a ConfigMap that keeps changing must not stall the gate forever).
pub(crate) const CAS_MAX_RETRIES: usize = 5;
/// The initial and maximum backoff between CAS retries (±20% jitter).
pub(crate) const CAS_BASE_DELAY: Duration = Duration::from_millis(50);
pub(crate) const CAS_MAX_DELAY: Duration = Duration::from_millis(400);

/// Compare-and-swap write: read the ConfigMap, apply `update`, write it back
/// on the observed `resourceVersion`. A conflict (or a create race) retries
/// with bounded, jittered backoff; any other API failure returns at once.
/// The write never succeeds silently: the caller sees the error.
async fn cas_write<F>(api: &dyn ConfigMapApi, mut update: F) -> Result<(), ConfigMapApiError>
where
    F: FnMut(&mut BTreeMap<String, String>),
{
    let mut delay = CAS_BASE_DELAY;
    for attempt in 0..=CAS_MAX_RETRIES {
        let outcome = match api.get().await {
            Ok(Some(mut configmap)) => {
                update(configmap.data.get_or_insert_default());
                api.replace(configmap).await
            }
            // The ConfigMap does not exist yet: create it (the create races
            // cleanly — a conflict means another replica created it, and the
            // next attempt reads and replaces it).
            Ok(None) => {
                let mut data = BTreeMap::new();
                update(&mut data);
                api.create(data).await
            }
            Err(err) => return Err(err),
        };
        match outcome {
            Ok(()) => return Ok(()),
            Err(ConfigMapApiError::Conflict) => {}
            Err(err) => return Err(err),
        }
        if attempt == CAS_MAX_RETRIES {
            break;
        }
        tokio::time::sleep(jittered_backoff(delay)).await;
        delay = (delay * 2).min(CAS_MAX_DELAY);
    }
    Err(ConfigMapApiError::Unavailable(format!(
        "the interlock write kept conflicting ({CAS_MAX_RETRIES} retries)"
    )))
}

/// Why `node` is not idle, or `None` when it is: no fresh `activity.*` entry
/// counts a session or request for it, and the newest activity in any entry
/// (expired ones included) is at least `idle_after` old. Without any recorded
/// activity the node is idle since `baseline` (unix milliseconds). An entry
/// that cannot be read counts as active.
fn busy_reason(
    data: &BTreeMap<String, String>,
    node: &str,
    idle_after: Duration,
    ttl: Duration,
    baseline: u64,
) -> Option<String> {
    let now = SystemTime::now();
    let mut last = None;
    for (key, value) in data
        .iter()
        .filter(|(key, _)| key.starts_with(ACTIVITY_PREFIX))
    {
        let Ok(entry) = serde_json::from_str::<ActivityEntry>(value) else {
            return Some(format!("the entry {key:?} cannot be parsed"));
        };
        if entry.counts.get(node).copied().unwrap_or(0) > 0 {
            if entry.is_fresh(now, ttl) {
                return Some(format!("{key:?} counts active sessions or requests"));
            }
            // A dead replica: the node was in use until its last heartbeat.
            last = last.max(Some(entry.heartbeat));
        }
        last = last.max(entry.last_activity.get(node).copied());
    }
    let idle_from = last
        .unwrap_or(baseline)
        .saturating_add(idle_after.as_millis() as u64);
    (idle_from > unix_millis(now)).then(|| "the last activity is too recent".to_string())
}

/// The power phase of one node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodePhase {
    Idle,
    Releasing,
    Suspending,
}

/// The durable power state of one node (`node.<name>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeState {
    pub epoch: u64,
    pub phase: NodePhase,
}

/// What the leader owns after a [`Interlock::claim`].
#[derive(Debug, Clone)]
pub struct Claimed {
    /// The ConfigMap UID, which the host guards pin.
    pub anchor: String,
    pub owner: String,
    pub nodes: BTreeMap<String, NodeState>,
    /// The whole ConfigMap data as of the claim.
    pub data: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InterlockError {
    /// Another process owns the interlock, or this one never claimed it.
    #[error("the interlock ownership was lost")]
    Lost,
    /// The node is in use or in the wrong phase.
    #[error("busy: {0}")]
    Busy(String),
    /// The API failed. The write may have landed: every leader call may be
    /// repeated, and `claim` returns the current state.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// The stored state or the call makes no sense.
    #[error("invalid: {0}")]
    Invalid(String),
}

impl From<ConfigMapApiError> for InterlockError {
    fn from(err: ConfigMapApiError) -> InterlockError {
        InterlockError::Unavailable(err.to_string())
    }
}

/// What this process remembers about its ownership.
#[derive(Debug, Clone)]
struct Leadership {
    anchor: String,
    /// Unix milliseconds of the takeover.
    claimed_at: u64,
    /// Nodes found `releasing` at the takeover: the outcome of that release is
    /// unknown, so they stay blocked until an operator resets the phase.
    blocked: BTreeSet<String>,
}

fn node_key(node: &str) -> String {
    format!("{NODE_PREFIX}{node}")
}

fn legacy_epoch(data: &BTreeMap<String, String>) -> Result<u64, InterlockError> {
    let Some(value) = data.get(LEGACY_EPOCH_KEY) else {
        return Ok(0);
    };
    let epoch: i64 = value
        .parse()
        .map_err(|_| InterlockError::Invalid(format!("the epoch {value:?} is not a number")))?;
    Ok(epoch.max(0) as u64)
}

/// The state the Python version left behind.
fn legacy_state(data: &BTreeMap<String, String>) -> Result<NodeState, InterlockError> {
    let phase = match data.get(LEGACY_PHASE_KEY).map(String::as_str) {
        None | Some("idle") => NodePhase::Idle,
        Some("releasing") => NodePhase::Releasing,
        Some("suspending") => NodePhase::Suspending,
        Some(other) => {
            return Err(InterlockError::Invalid(format!("unknown phase {other:?}")));
        }
    };
    Ok(NodeState {
        epoch: legacy_epoch(data)?,
        phase,
    })
}

fn stored_state(
    data: &BTreeMap<String, String>,
    node: &str,
) -> Result<Option<NodeState>, InterlockError> {
    let key = node_key(node);
    data.get(&key)
        .map(|value| {
            serde_json::from_str(value)
                .map_err(|err| InterlockError::Invalid(format!("{key} cannot be parsed: {err}")))
        })
        .transpose()
}

/// Store the node state and keep the legacy `epoch` the high-water mark: a
/// rollback to the Python version must never send a stale epoch.
fn store_state(
    data: &mut BTreeMap<String, String>,
    node: &str,
    state: NodeState,
) -> Result<(), InterlockError> {
    if state.epoch > legacy_epoch(data)? {
        data.insert(LEGACY_EPOCH_KEY.to_string(), state.epoch.to_string());
    }
    let json = serde_json::to_string(&state).expect("the node state is always serializable");
    data.insert(node_key(node), json);
    Ok(())
}

/// The keys only the leader writes: when they match a write whose response was
/// lost, that write landed.
fn leader_keys(data: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    data.iter()
        .filter(|(key, _)| {
            *key == OWNER_KEY || *key == LEGACY_EPOCH_KEY || key.starts_with(NODE_PREFIX)
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// 32 random hex digits. `RandomState` is seeded by the operating system.
fn random_owner() -> String {
    use std::hash::{BuildHasher, Hasher, RandomState};
    let random = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", random(), random())
}

/// One claim this replica granted: the gate and node it counts towards and
/// whether its release already decremented the count (the release queue
/// re-offers a failed claim; the retry must not decrement twice).
#[derive(Debug, Clone)]
struct ClaimRecord {
    key: (u64, String),
    released: bool,
}

/// Rolls a claim back unless the acquire completed: covers a failed write and
/// a caller that timed out and dropped the acquire mid-write.
struct PendingClaim {
    interlock: Arc<Interlock>,
    serial: u64,
    granted: bool,
}

impl Drop for PendingClaim {
    fn drop(&mut self) {
        if !self.granted {
            self.interlock.mark_released(self.serial);
            self.interlock.forget_claim(self.serial);
        }
    }
}

/// The durable interlock of one replica: its activity entry in the shared
/// ConfigMap plus the local claim bookkeeping (the counts and the claim
/// registry). All gate calls of one listener are serialised by the listener's
/// gate mutex, so the local state sees one call at a time; the heartbeat task
/// is the only concurrent writer and the CAS protects it.
pub struct Interlock {
    api: Arc<dyn ConfigMapApi>,
    pod_name: String,
    settings: InterlockSettings,
    /// The active session count per gate (listener) and node.
    counts: StdMutex<BTreeMap<(u64, String), usize>>,
    /// The id of the next gate.
    next_gate: AtomicU64,
    /// The claims this replica granted: the claim serial -> record.
    claims: StdMutex<HashMap<u64, ClaimRecord>>,
    /// The requests and the last activity this replica saw.
    activity: Arc<InMemoryActivity>,
    /// Identifies this process as the leader.
    owner: String,
    /// Set while this process owns the leader keys.
    leadership: StdMutex<Option<Leadership>>,
}

impl Interlock {
    pub fn new(
        api: Arc<dyn ConfigMapApi>,
        pod_name: String,
        settings: InterlockSettings,
        activity: Arc<InMemoryActivity>,
    ) -> Interlock {
        Interlock {
            api,
            pod_name,
            settings,
            counts: StdMutex::new(BTreeMap::new()),
            next_gate: AtomicU64::new(0),
            claims: StdMutex::new(HashMap::new()),
            activity,
            owner: random_owner(),
            leadership: StdMutex::new(None),
        }
    }

    /// This replica's ConfigMap key.
    fn key(&self) -> String {
        format!("{ACTIVITY_PREFIX}{}", self.pod_name)
    }

    /// The session count per node, summed over the gates.
    fn counts_per_node(&self) -> BTreeMap<String, usize> {
        let mut totals = BTreeMap::new();
        for ((_, node), count) in self
            .counts
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
        {
            *totals.entry(node.clone()).or_default() += count;
        }
        totals
    }

    /// This replica's entry: the live counts and a fresh heartbeat.
    fn entry(&self) -> ActivityEntry {
        let mut counts = self.counts_per_node();
        let mut last_activity = BTreeMap::new();
        for (node, (active, last)) in self.activity.snapshot() {
            if active > 0 {
                // The tracker counts HTTP requests and TCP sessions, the claims
                // only the sessions: the larger number holds both once.
                let count = counts.entry(node.clone()).or_default();
                *count = (*count).max(active as usize);
            }
            if let Some(last) = last {
                last_activity.insert(node, unix_millis(last));
            }
        }
        ActivityEntry {
            counts,
            heartbeat: now_millis(),
            last_activity,
        }
    }

    /// Put this replica's live entry into `data`; returns the entry. A
    /// restarted container keeps the last activity its predecessor recorded.
    fn insert_entry(&self, data: &mut BTreeMap<String, String>) -> ActivityEntry {
        let mut entry = self.entry();
        let stored = data
            .get(&self.key())
            .and_then(|value| serde_json::from_str::<ActivityEntry>(value).ok());
        for (node, last) in stored
            .map(|stored| stored.last_activity)
            .into_iter()
            .flatten()
        {
            let newest = entry.last_activity.entry(node).or_default();
            *newest = last.max(*newest);
        }
        // The entry is a plain struct: serialization cannot fail.
        let json =
            serde_json::to_string(&entry).expect("the activity entry is always serializable");
        data.insert(self.key(), json);
        entry
    }

    /// Write this replica's entry (counts + heartbeat) with compare-and-swap.
    async fn write_entry(&self) -> Result<(), ConfigMapApiError> {
        let mut written = BTreeMap::new();
        // Built after each read, not once up front: a retry must carry the
        // current counts, or it would overwrite a newer write with stale ones.
        cas_write(self.api.as_ref(), |data| {
            written = self.insert_entry(data).last_activity;
        })
        .await?;
        for (node, last) in written {
            self.activity.published(
                &node,
                UNIX_EPOCH + Duration::from_millis(last),
                self.settings.heartbeat_interval,
            );
        }
        Ok(())
    }

    /// Refresh the heartbeat of this replica's entry (no count change). A
    /// replica that cannot write lets its entry expire: readers then stop
    /// counting its sessions (the TTL).
    pub async fn beat(&self) -> Result<(), ConfigMapApiError> {
        self.write_entry().await
    }

    #[cfg(test)]
    pub fn local_counts(&self) -> BTreeMap<String, usize> {
        self.counts_per_node()
    }

    /// Increment the count of `key` and register the claim. The counts and
    /// the registry are updated under both locks in the fixed order
    /// (counts, then claims) — the release path takes them the same way.
    fn register_claim(&self, serial: u64, key: (u64, String)) {
        let mut counts = self.counts.lock().unwrap_or_else(|err| err.into_inner());
        let mut claims = self.claims.lock().unwrap_or_else(|err| err.into_inner());
        *counts.entry(key.clone()).or_default() += 1;
        claims.insert(
            serial,
            ClaimRecord {
                key,
                released: false,
            },
        );
    }

    /// Mark the claim released and decrement its node's count (once).
    /// Returns `None` when the claim is unknown (already released or never
    /// granted by this replica — the idempotent release path).
    fn mark_released(&self, serial: u64) -> Option<()> {
        let mut counts = self.counts.lock().unwrap_or_else(|err| err.into_inner());
        let mut claims = self.claims.lock().unwrap_or_else(|err| err.into_inner());
        let record = claims.get_mut(&serial)?;
        if !record.released {
            record.released = true;
            if let Some(count) = counts.get_mut(&record.key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    counts.remove(&record.key);
                }
            }
        }
        Some(())
    }

    /// Drop the claim registration once its release is durable.
    fn forget_claim(&self, serial: u64) {
        self.claims
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&serial);
    }

    /// Set the count of `key` to `live` (the
    /// reconcile repair: the durable state matches the live count).
    fn set_count(&self, key: (u64, String), live: usize) {
        let mut counts = self.counts.lock().unwrap_or_else(|err| err.into_inner());
        if live == 0 {
            counts.remove(&key);
        } else {
            counts.insert(key, live);
        }
    }
}

/// The leader side. The caller holds the leader lease and makes the first claim
/// of a leadership alone; after that, calls for different nodes may overlap.
impl Interlock {
    /// Forget the ownership at the start of a leadership: another process may
    /// have taken over since the last one, so the next claim decides again.
    pub fn resign(&self) {
        *self.lock_leadership() = None;
    }

    /// Read the state and take it over when another process owned it: a
    /// takeover sets `owner` and raises every node epoch, which fences the
    /// predecessor's requests at the host guards. Call it again to refresh.
    ///
    /// After [`InterlockError::Lost`] the next call takes over again, so the
    /// caller must first see itself become leader again.
    pub async fn claim(&self, nodes: &[String]) -> Result<Claimed, InterlockError> {
        let previous = self.leadership();
        if previous.is_none() && self.api.get().await?.is_none() {
            match self.api.create(BTreeMap::new()).await {
                Ok(()) | Err(ConfigMapApiError::Conflict) => {}
                Err(err) => return Err(err.into()),
            }
        }
        let (leadership, claimed) = self
            .leader_write(|anchor, data| {
                let mut leadership = match &previous {
                    Some(_) => self.owned(anchor, data)?,
                    None => Leadership {
                        anchor: anchor.to_string(),
                        claimed_at: now_millis(),
                        blocked: BTreeSet::new(),
                    },
                };
                // Already ours without a previous claim: the response of an
                // earlier takeover was lost.
                let takeover = data.get(OWNER_KEY) != Some(&self.owner);
                let legacy = legacy_state(data)?;
                // Only the Python version raises `epoch` above all node epochs.
                // Otherwise the legacy phase is old and says nothing anymore.
                let highest = data
                    .keys()
                    .filter_map(|key| key.strip_prefix(NODE_PREFIX))
                    .filter_map(|node| stored_state(data, node).ok()?)
                    .map(|state| state.epoch)
                    .max();
                let python_ran = takeover && Some(legacy.epoch) > highest;
                let mut states = BTreeMap::new();
                for node in nodes {
                    let stored = stored_state(data, node)?;
                    let mut state = stored.unwrap_or(NodeState {
                        epoch: legacy.epoch,
                        phase: if python_ran {
                            legacy.phase
                        } else {
                            NodePhase::Idle
                        },
                    });
                    if python_ran {
                        state.epoch = legacy.epoch;
                        if legacy.phase == NodePhase::Releasing {
                            state.phase = NodePhase::Releasing;
                        }
                    }
                    if state.phase == NodePhase::Releasing {
                        if previous.is_none() || stored.is_none() {
                            leadership.blocked.insert(node.clone());
                        }
                    } else if leadership.blocked.remove(node) || takeover || stored.is_none() {
                        // A guard may have seen any epoch up to the legacy one.
                        state.epoch = state.epoch.max(legacy.epoch) + 1;
                    }
                    if stored != Some(state) {
                        store_state(data, node, state)?;
                    }
                    states.insert(node.clone(), state);
                }
                data.insert(OWNER_KEY.to_string(), self.owner.clone());
                self.prune(data);
                Ok((
                    leadership,
                    Claimed {
                        anchor: anchor.to_string(),
                        owner: self.owner.clone(),
                        nodes: states,
                        data: data.clone(),
                    },
                ))
            })
            .await?;
        for node in &leadership.blocked {
            if !previous
                .as_ref()
                .is_some_and(|previous| previous.blocked.contains(node))
            {
                tracing::warn!(
                    %node,
                    key = %node_key(node),
                    "a previous leader did not finish releasing the gates of this node; \
                     it stays blocked until an operator sets the phase in this key to idle"
                );
            }
        }
        *self.lock_leadership() = Some(leadership);
        Ok(claimed)
    }

    /// Move an idle node to `suspending`; [`InterlockError::Busy`] when it is
    /// in use. Repeating the call for a suspending node checks the activity
    /// again and changes nothing.
    pub async fn begin_suspend(
        &self,
        node: &str,
        idle_after: Duration,
    ) -> Result<NodeState, InterlockError> {
        self.leader_write(|anchor, data| {
            let (leadership, mut state) = self.owned_node(anchor, data, node)?;
            if state.phase == NodePhase::Releasing {
                return Err(InterlockError::Busy(format!("{node} is releasing")));
            }
            self.insert_entry(data);
            if let Some(reason) = self.busy(data, node, idle_after, &leadership) {
                return Err(InterlockError::Busy(reason));
            }
            state.phase = NodePhase::Suspending;
            store_state(data, node, state)?;
            Ok(state)
        })
        .await
    }

    /// Move a node between phases. A node already in `to` succeeds, so the
    /// call can be repeated after an unknown outcome. Only
    /// [`begin_suspend`](Interlock::begin_suspend) leads to `suspending`.
    pub async fn transition(
        &self,
        node: &str,
        from: NodePhase,
        to: NodePhase,
    ) -> Result<(), InterlockError> {
        if to == NodePhase::Suspending {
            return Err(InterlockError::Invalid(
                "a suspend must start with begin_suspend".to_string(),
            ));
        }
        self.leader_write(|anchor, data| {
            let (_, mut state) = self.owned_node(anchor, data, node)?;
            if state.phase == to {
                return Ok(());
            }
            if state.phase != from {
                return Err(InterlockError::Busy(format!(
                    "{node} is {:?}, not {from:?}",
                    state.phase
                )));
            }
            state.phase = to;
            store_state(data, node, state)
        })
        .await
    }

    /// Raise the epoch of a suspending node, so a suspend request still in
    /// transit is refused by the host guard once the new epoch is fenced.
    pub async fn retire_epoch(&self, node: &str) -> Result<u64, InterlockError> {
        self.leader_write(|anchor, data| {
            let (_, mut state) = self.owned_node(anchor, data, node)?;
            if state.phase != NodePhase::Suspending {
                return Err(InterlockError::Busy(format!("{node} is not suspending")));
            }
            state.epoch += 1;
            store_state(data, node, state)?;
            Ok(state.epoch)
        })
        .await
    }

    /// Whether `node` has been unused for `idle_after`, cluster-wide.
    pub async fn node_idle(
        &self,
        node: &str,
        idle_after: Duration,
    ) -> Result<bool, InterlockError> {
        let configmap = self.api.get().await?.unwrap_or_default();
        let anchor = configmap.metadata.uid.unwrap_or_default();
        let mut data = configmap.data.unwrap_or_default();
        let leadership = self.forget_if_lost(self.owned(&anchor, &data))?;
        self.insert_entry(&mut data);
        let reason = self.busy(&data, node, idle_after, &leadership);
        if let Some(reason) = &reason {
            tracing::debug!(%node, %reason, "the node is not idle");
        }
        Ok(reason.is_none())
    }

    /// Whether a live session or request on any replica needs `node`. Unlike
    /// for a suspend, an entry that cannot be read does not count: it would
    /// wake the node forever.
    pub fn in_use(&self, claimed: &Claimed, node: &str) -> bool {
        let now = SystemTime::now();
        let mut data = claimed.data.clone();
        self.insert_entry(&mut data);
        data.iter()
            .filter(|(key, _)| key.starts_with(ACTIVITY_PREFIX))
            .filter_map(|(_, value)| serde_json::from_str::<ActivityEntry>(value).ok())
            .any(|entry| {
                entry.is_fresh(now, self.settings.entry_ttl)
                    && entry.counts.get(node).is_some_and(|count| *count > 0)
            })
    }

    fn lock_leadership(&self) -> std::sync::MutexGuard<'_, Option<Leadership>> {
        self.leadership
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn leadership(&self) -> Option<Leadership> {
        self.lock_leadership().clone()
    }

    fn forget_if_lost<T>(&self, result: Result<T, InterlockError>) -> Result<T, InterlockError> {
        if matches!(result, Err(InterlockError::Lost)) {
            *self.lock_leadership() = None;
        }
        result
    }

    /// Our leadership, when the stored state still belongs to it.
    fn owned(
        &self,
        anchor: &str,
        data: &BTreeMap<String, String>,
    ) -> Result<Leadership, InterlockError> {
        self.leadership()
            .filter(|leadership| {
                leadership.anchor == anchor && data.get(OWNER_KEY) == Some(&self.owner)
            })
            .ok_or(InterlockError::Lost)
    }

    fn owned_node(
        &self,
        anchor: &str,
        data: &BTreeMap<String, String>,
        node: &str,
    ) -> Result<(Leadership, NodeState), InterlockError> {
        let leadership = self.owned(anchor, data)?;
        if leadership.blocked.contains(node) {
            return Err(InterlockError::Busy(format!(
                "{node} needs operator recovery: an earlier gate release did not finish"
            )));
        }
        let state = stored_state(data, node)?
            .ok_or_else(|| InterlockError::Invalid(format!("{node} was never claimed")))?;
        Ok((leadership, state))
    }

    fn busy(
        &self,
        data: &BTreeMap<String, String>,
        node: &str,
        idle_after: Duration,
        leadership: &Leadership,
    ) -> Option<String> {
        busy_reason(
            data,
            node,
            idle_after,
            self.settings.entry_ttl,
            leadership.claimed_at,
        )
    }

    /// Drop the entries of long-gone replicas; unreadable ones stay.
    // shortcut: forgets activity older than a day, upgrade if idleAfterMinutes may exceed 24 h
    fn prune(&self, data: &mut BTreeMap<String, String>) {
        let age = self.settings.entry_ttl.max(PRUNE_AGE);
        let now = SystemTime::now();
        data.retain(|key, value| {
            !key.starts_with(ACTIVITY_PREFIX)
                || serde_json::from_str::<ActivityEntry>(value)
                    .map_or(true, |entry| entry.is_fresh(now, age))
        });
    }

    /// Compare-and-swap for the leader: `decide` gets the ConfigMap UID and the
    /// data, and runs again on the fresh state of every attempt. A write whose
    /// outcome is unknown is looked up instead of being decided twice.
    async fn leader_write<T>(
        &self,
        mut decide: impl FnMut(&str, &mut BTreeMap<String, String>) -> Result<T, InterlockError>,
    ) -> Result<T, InterlockError> {
        let mut delay = CAS_BASE_DELAY;
        let mut unknown: Option<(BTreeMap<String, String>, T)> = None;
        let mut failure = ConfigMapApiError::Conflict;
        for attempt in 0..=CAS_MAX_RETRIES {
            if attempt > 0 {
                tokio::time::sleep(jittered_backoff(delay)).await;
                delay = (delay * 2).min(CAS_MAX_DELAY);
            }
            let Some(mut configmap) = self.api.get().await? else {
                return self.forget_if_lost(Err(InterlockError::Lost));
            };
            let anchor = configmap.metadata.uid.clone().unwrap_or_default();
            let data = configmap.data.get_or_insert_default();
            if let Some((keys, value)) = unknown.take() {
                if keys == leader_keys(data) {
                    return Ok(value);
                }
                unknown = Some((keys, value));
            }
            let before = data.clone();
            let value = self.forget_if_lost(decide(&anchor, data))?;
            if *data == before {
                return Ok(value);
            }
            let keys = leader_keys(data);
            match self.api.replace(configmap).await {
                Ok(()) => return Ok(value),
                Err(err) => {
                    if err != ConfigMapApiError::Conflict {
                        unknown = Some((keys, value));
                    }
                    failure = err;
                }
            }
        }
        Err(failure.into())
    }
}

/// The [`SessionGate`] on top of the ConfigMap interlock: acquire increments
/// this replica's count for the node, release decrements it (idempotent per
/// claim), reconcile rewrites the entry from the live count. An unreachable
/// API fails with [`GateError::Unavailable`] — the gate never silently
/// succeeds. Create one per listener (see the module docs).
pub struct InterlockGate {
    interlock: Arc<Interlock>,
    id: u64,
}

impl InterlockGate {
    pub fn new(interlock: Arc<Interlock>) -> InterlockGate {
        let id = interlock.next_gate.fetch_add(1, Ordering::Relaxed);
        InterlockGate { interlock, id }
    }

    #[cfg(test)]
    pub fn interlock(&self) -> &Arc<Interlock> {
        &self.interlock
    }
}

impl SessionGate for InterlockGate {
    fn acquire(&self, node: &str) -> BoxFuture<'static, Result<SessionClaim, GateError>> {
        let interlock = Arc::clone(&self.interlock);
        let node = node.to_string();
        let key = (self.id, node.clone());
        Box::pin(async move {
            let claim = SessionClaim::new(format!("interlock:{node}"));
            // The count enters before the write and rolls back unless the
            // write lands: a claim that was not granted is not counted.
            interlock.register_claim(claim.serial(), key);
            let mut pending = PendingClaim {
                interlock: Arc::clone(&interlock),
                serial: claim.serial(),
                granted: false,
            };
            interlock.write_entry().await.map_err(|err| {
                GateError::Unavailable(format!("the interlock acquire failed: {err}"))
            })?;
            pending.granted = true;
            Ok(claim)
        })
    }

    fn release(&self, claim: SessionClaim) -> BoxFuture<'static, Result<(), GateError>> {
        let interlock = Arc::clone(&self.interlock);
        Box::pin(async move {
            // Idempotent per claim: an unknown serial (the release already
            // landed, or the claim was never granted by this replica)
            // succeeds. A known claim decrements once (the `released` flag
            // guards the retry queue's re-offers) and rewrites the entry.
            if interlock.mark_released(claim.serial()).is_none() {
                return Ok(());
            }
            match interlock.write_entry().await {
                Ok(()) => {
                    interlock.forget_claim(claim.serial());
                    Ok(())
                }
                Err(err) => {
                    // The count is already decremented; the retry queue
                    // re-offers the claim and the retry rewrites the entry
                    // without decrementing again.
                    Err(GateError::Unavailable(format!(
                        "the interlock release failed: {err}"
                    )))
                }
            }
        })
    }

    fn reconcile(&self, node: &str, live: usize) -> BoxFuture<'static, Result<(), GateError>> {
        let interlock = Arc::clone(&self.interlock);
        let key = (self.id, node.to_string());
        Box::pin(async move {
            // The repair: this replica's entry for `node` is rewritten from
            // the live count (the durable state matches the sessions the
            // listener holds, releases and queues).
            interlock.set_count(key, live);
            match interlock.write_entry().await {
                Ok(()) => Ok(()),
                Err(err) => Err(GateError::Unavailable(format!(
                    "the interlock reconcile failed: {err}"
                ))),
            }
        })
    }
}

/// Spawn the heartbeat task: refresh this replica's entry every
/// `heartbeat_interval`, and sooner when the tracker has activity the other
/// replicas must learn of. It has no shutdown on purpose: sessions still drain
/// after the shutdown signal and must stay counted until the process exits.
/// A failed beat is logged and the next one retries; each beat is bounded so
/// a hung call cannot let the entry of a busy replica expire.
pub fn spawn_heartbeat(interlock: Arc<Interlock>) -> tokio::task::JoinHandle<()> {
    let interval = interlock.settings.heartbeat_interval;
    tokio::spawn(async move {
        loop {
            // Bounds the write rate under a stream of short requests.
            let spacing = PUBLISH_SPACING.min(interval / 2);
            tokio::time::sleep(spacing).await;
            tokio::select! {
                () = tokio::time::sleep(interval - spacing) => {}
                () = interlock.activity.publish_needed() => {}
            }
            // The rest of the burst is part of the write below.
            let _ = interlock.activity.publish_needed().now_or_never();
            match tokio::time::timeout(interval, interlock.beat()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!(error = %err, "the interlock heartbeat failed"),
                Err(_) => tracing::warn!("the interlock heartbeat timed out"),
            }
        }
    })
}

/// The production [`ConfigMapApi`] on `kube`: one ConfigMap in one namespace.
pub mod kube_api {
    use super::{BTreeMap, ConfigMap, ConfigMapApi, ConfigMapApiError, Duration};
    use futures_util::future::BoxFuture;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use kube::api::PostParams;

    /// Bounds every API call: a hung one must not stall the caller.
    const CALL_TIMEOUT: Duration = Duration::from_secs(5);

    /// A [`ConfigMapApi`] backed by the Kubernetes ConfigMap API.
    pub struct KubeConfigMapApi {
        client: kube::Client,
        namespace: String,
        name: String,
    }

    impl KubeConfigMapApi {
        pub fn new(client: kube::Client, namespace: String, name: String) -> KubeConfigMapApi {
            KubeConfigMapApi {
                client,
                namespace,
                name,
            }
        }

        fn api(&self) -> kube::Api<ConfigMap> {
            kube::Api::namespaced(self.client.clone(), &self.namespace)
        }
    }

    async fn bounded<T>(
        call: impl std::future::Future<Output = Result<T, kube::Error>>,
    ) -> Result<T, ConfigMapApiError> {
        match tokio::time::timeout(CALL_TIMEOUT, call).await {
            Ok(result) => result.map_err(map_error),
            Err(_) => Err(ConfigMapApiError::Unavailable(
                "the call timed out".to_string(),
            )),
        }
    }

    fn map_error(err: kube::Error) -> ConfigMapApiError {
        match err {
            // A compare-and-swap conflict: the ConfigMap exists (create) or
            // changed underneath (replace).
            kube::Error::Api(api) if api.code == 409 => ConfigMapApiError::Conflict,
            kube::Error::Api(api) => ConfigMapApiError::Status(api.code, api.message),
            other => ConfigMapApiError::Unavailable(other.to_string()),
        }
    }

    impl ConfigMapApi for KubeConfigMapApi {
        fn get(&self) -> BoxFuture<'static, Result<Option<ConfigMap>, ConfigMapApiError>> {
            let api = self.api();
            let name = self.name.clone();
            // A missing ConfigMap is not an error: the first write creates it.
            Box::pin(async move { bounded(api.get_opt(&name)).await })
        }

        fn create(
            &self,
            data: BTreeMap<String, String>,
        ) -> BoxFuture<'static, Result<(), ConfigMapApiError>> {
            let api = self.api();
            let configmap = ConfigMap {
                metadata: ObjectMeta {
                    name: Some(self.name.clone()),
                    namespace: Some(self.namespace.clone()),
                    ..Default::default()
                },
                data: Some(data),
                ..Default::default()
            };
            Box::pin(async move {
                bounded(api.create(&PostParams::default(), &configmap))
                    .await
                    .map(|_| ())
            })
        }

        fn replace(
            &self,
            configmap: ConfigMap,
        ) -> BoxFuture<'static, Result<(), ConfigMapApiError>> {
            let api = self.api();
            let name = self.name.clone();
            Box::pin(async move {
                bounded(api.replace(&name, &PostParams::default(), &configmap))
                    .await
                    .map(|_| ())
            })
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::activity::ActivityTracker;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    type Edit = Box<dyn FnOnce(&mut BTreeMap<String, String>) + Send>;

    /// The ConfigMap API fake: the tests steer the stored data and script
    /// the failures and conflicts; every call is recorded.
    #[derive(Default)]
    pub struct FakeConfigMapApi {
        /// The stored `(data, resourceVersion)`.
        state: StdMutex<Option<(BTreeMap<String, String>, u64)>>,
        /// The next N `get` calls fail with `Unavailable`.
        fail_gets: StdMutex<usize>,
        /// The next N `replace` calls fail with `Unavailable`.
        fail_replaces: StdMutex<usize>,
        /// The next N `replace` calls fail with `Conflict`.
        conflict_replaces: StdMutex<usize>,
        /// The next `replace` lands, but its response is lost.
        lose_response: StdMutex<bool>,
        /// Another writer's edit that lands right before the next `replace`.
        interleave: StdMutex<Option<Edit>>,
        /// Every call, in order: `"get"`, `"create"`, `"replace:<rv>"`.
        calls: StdMutex<Vec<String>>,
    }

    impl FakeConfigMapApi {
        pub fn seed(&self, data: BTreeMap<String, String>) {
            *self.state.lock().unwrap() = Some((data, 1));
        }

        pub fn fail_gets(&self, count: usize) {
            *self.fail_gets.lock().unwrap() = count;
        }

        pub fn fail_replaces(&self, count: usize) {
            *self.fail_replaces.lock().unwrap() = count;
        }

        pub fn conflict_replaces(&self, count: usize) {
            *self.conflict_replaces.lock().unwrap() = count;
        }

        pub fn lose_response(&self) {
            *self.lose_response.lock().unwrap() = true;
        }

        pub fn interleave(
            &self,
            edit: impl FnOnce(&mut BTreeMap<String, String>) + Send + 'static,
        ) {
            *self.interleave.lock().unwrap() = Some(Box::new(edit));
        }

        /// Edit the stored data like another writer.
        pub fn edit(&self, edit: impl FnOnce(&mut BTreeMap<String, String>)) {
            let mut state = self.state.lock().unwrap();
            let (data, version) = state.as_mut().expect("the ConfigMap exists");
            edit(data);
            *version += 1;
        }

        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        pub fn count_calls(&self, prefix: &str) -> usize {
            self.calls()
                .iter()
                .filter(|call| call.starts_with(prefix))
                .count()
        }

        pub fn data(&self) -> BTreeMap<String, String> {
            self.state
                .lock()
                .unwrap()
                .as_ref()
                .map(|(data, _)| data.clone())
                .unwrap_or_default()
        }

        /// The stored entry of `pod`, parsed.
        pub fn entry(&self, pod: &str) -> Option<ActivityEntry> {
            self.data()
                .get(&format!("activity.{pod}"))
                .and_then(|value| serde_json::from_str(value).ok())
        }
    }

    impl ConfigMapApi for FakeConfigMapApi {
        fn get(&self) -> BoxFuture<'static, Result<Option<ConfigMap>, ConfigMapApiError>> {
            self.calls.lock().unwrap().push("get".to_string());
            let fail = {
                let mut pending = self.fail_gets.lock().unwrap();
                if *pending > 0 {
                    *pending -= 1;
                    true
                } else {
                    false
                }
            };
            if fail {
                return Box::pin(async {
                    Err(ConfigMapApiError::Unavailable(
                        "the fake API is down".to_string(),
                    ))
                });
            }
            let state = self.state.lock().unwrap().clone();
            Box::pin(async move {
                Ok(state.map(|(data, version)| ConfigMap {
                    metadata: ObjectMeta {
                        resource_version: Some(version.to_string()),
                        uid: Some(ANCHOR.to_string()),
                        ..Default::default()
                    },
                    data: Some(data),
                    ..Default::default()
                }))
            })
        }

        fn create(
            &self,
            data: BTreeMap<String, String>,
        ) -> BoxFuture<'static, Result<(), ConfigMapApiError>> {
            self.calls.lock().unwrap().push("create".to_string());
            let fail = {
                let mut pending = self.fail_replaces.lock().unwrap();
                if *pending > 0 {
                    *pending -= 1;
                    true
                } else {
                    false
                }
            };
            if fail {
                return Box::pin(async {
                    Err(ConfigMapApiError::Unavailable(
                        "the fake API is down".to_string(),
                    ))
                });
            }
            // A create only lands when the ConfigMap is absent (the natural 409).
            let mut state = self.state.lock().unwrap();
            if state.is_some() {
                return Box::pin(async { Err(ConfigMapApiError::Conflict) });
            }
            *state = Some((data, 1));
            Box::pin(async { Ok(()) })
        }

        fn replace(
            &self,
            configmap: ConfigMap,
        ) -> BoxFuture<'static, Result<(), ConfigMapApiError>> {
            let resource_version = configmap.metadata.resource_version.unwrap_or_default();
            let data = configmap.data.unwrap_or_default();
            if let Some(edit) = self.interleave.lock().unwrap().take() {
                self.edit(edit);
            }
            self.calls
                .lock()
                .unwrap()
                .push(format!("replace:{resource_version}"));
            let fail = {
                let mut pending = self.fail_replaces.lock().unwrap();
                if *pending > 0 {
                    *pending -= 1;
                    true
                } else {
                    false
                }
            };
            if fail {
                return Box::pin(async {
                    Err(ConfigMapApiError::Unavailable(
                        "the fake API is down".to_string(),
                    ))
                });
            }
            let conflict = {
                let mut pending = self.conflict_replaces.lock().unwrap();
                if *pending > 0 {
                    *pending -= 1;
                    true
                } else {
                    false
                }
            };
            if conflict {
                return Box::pin(async { Err(ConfigMapApiError::Conflict) });
            }
            let mut state = self.state.lock().unwrap();
            // The natural compare-and-swap: the replace only lands when the
            // resourceVersion still matches.
            if !state
                .as_ref()
                .is_some_and(|(_, version)| version.to_string() == resource_version)
            {
                return Box::pin(async { Err(ConfigMapApiError::Conflict) });
            }
            let next = state.as_ref().map_or(1, |(_, version)| version + 1);
            *state = Some((data, next));
            if std::mem::take(&mut *self.lose_response.lock().unwrap()) {
                return Box::pin(async {
                    Err(ConfigMapApiError::Unavailable("timed out".to_string()))
                });
            }
            Box::pin(async { Ok(()) })
        }
    }

    const ANCHOR: &str = "8c3f1b0e-0000-4000-8000-000000000001";

    /// Whether a fresh entry counts a session for `node`.
    fn in_use(api: &FakeConfigMapApi, node: &str) -> bool {
        let ttl = fast_settings().entry_ttl;
        busy_reason(&api.data(), node, Duration::ZERO, ttl, 0).is_some()
    }

    fn fast_settings() -> InterlockSettings {
        InterlockSettings {
            heartbeat_interval: Duration::from_millis(20),
            entry_ttl: Duration::from_millis(120),
        }
    }

    fn gate(api: Arc<FakeConfigMapApi>, pod: &str) -> InterlockGate {
        let interlock = Arc::new(Interlock::new(
            api,
            pod.to_string(),
            fast_settings(),
            Arc::default(),
        ));
        InterlockGate::new(Arc::clone(&interlock))
    }

    #[tokio::test]
    async fn acquire_writes_the_own_key_with_the_count_and_heartbeat() {
        let api = Arc::new(FakeConfigMapApi::default());
        let gate = gate(Arc::clone(&api), "pod-a");
        let claim = gate.acquire("desktop").await.expect("acquire");
        let entry = api.entry("pod-a").expect("the entry was written");
        assert_eq!(entry.counts.get("desktop"), Some(&1));
        assert!(
            entry.is_fresh(SystemTime::now(), Duration::from_secs(45)),
            "the heartbeat must be fresh"
        );
        // The claim carries the node for the logs; the release decrements.
        assert_eq!(claim.id(), "interlock:desktop");
        gate.release(claim).await.expect("release");
        let entry = api.entry("pod-a").expect("the entry was rewritten");
        assert_eq!(entry.counts.get("desktop"), None);
    }

    #[tokio::test]
    async fn a_cas_conflict_retries_the_write_until_it_lands() {
        let api = Arc::new(FakeConfigMapApi::default());
        // The ConfigMap exists (another replica created it): the writes go
        // through the replace path the conflicts script.
        api.seed(BTreeMap::new());
        let gate = gate(Arc::clone(&api), "pod-a");
        // Two conflicts (another replica wrote in between), then the write
        // lands: the acquire succeeds and the entry is stored.
        api.conflict_replaces(2);
        let _claim = gate
            .acquire("desktop")
            .await
            .expect("acquire after conflicts");
        assert_eq!(
            api.count_calls("replace"),
            3,
            "the conflicting writes must be retried: {:?}",
            api.calls()
        );
        assert_eq!(api.entry("pod-a").unwrap().counts.get("desktop"), Some(&1));
    }

    #[tokio::test]
    async fn conflicts_beyond_the_bound_fail_unavailable_and_roll_back() {
        let api = Arc::new(FakeConfigMapApi::default());
        api.seed(BTreeMap::new());
        let gate = gate(Arc::clone(&api), "pod-a");
        // The ConfigMap keeps changing: the bounded retries give up with
        // `Unavailable` (never a silent success) and the local count rolls
        // back.
        api.conflict_replaces(100);
        let result = gate.acquire("desktop").await;
        assert!(
            matches!(result, Err(GateError::Unavailable(_))),
            "a write that keeps conflicting must fail unavailable: {result:?}"
        );
        assert!(
            api.count_calls("replace") <= CAS_MAX_RETRIES + 1,
            "the retry bound was exceeded: {:?}",
            api.calls()
        );
        assert_eq!(
            gate.interlock().local_counts().get("desktop"),
            None,
            "the failed acquire must roll the count back"
        );
    }

    #[tokio::test]
    async fn a_write_that_cannot_land_fails_unavailable_and_rolls_back() {
        let api = Arc::new(FakeConfigMapApi::default());
        // The ConfigMap exists but every write is rejected (the API is down
        // for the writes): the acquire fails with `Unavailable` — never a
        // silent success — and the local count rolls back.
        api.seed(BTreeMap::new());
        api.fail_replaces(1000);
        let gate = gate(Arc::clone(&api), "pod-a");
        assert!(matches!(
            gate.acquire("desktop").await,
            Err(GateError::Unavailable(_))
        ));
        assert_eq!(
            gate.interlock().local_counts().get("desktop"),
            None,
            "the failed acquire must roll the count back"
        );
    }

    #[tokio::test]
    async fn the_api_down_fails_every_gate_call_with_unavailable() {
        let api = Arc::new(FakeConfigMapApi::default());
        let gate = gate(Arc::clone(&api), "pod-a");
        // A healthy start: the acquire lands.
        let claim = gate.acquire("desktop").await.expect("acquire");
        // The ConfigMap goes down: release and reconcile fail with
        // `Unavailable` — the gate never silently succeeds.
        api.fail_gets(1000);
        assert!(matches!(
            gate.release(claim).await,
            Err(GateError::Unavailable(_))
        ));
        assert!(matches!(
            gate.reconcile("desktop", 3).await,
            Err(GateError::Unavailable(_))
        ));
        // A fresh acquire fails too and rolls its count back: the durable
        // state never counts a claim that was not granted.
        assert!(matches!(
            gate.acquire("media").await,
            Err(GateError::Unavailable(_))
        ));
        assert_eq!(
            gate.interlock().local_counts().get("media"),
            None,
            "the failed acquire must roll the count back"
        );
        // The release of an unknown claim (never granted, or already
        // released) still succeeds — the idempotent path needs no API.
        gate.release(SessionClaim::new("interlock:unknown"))
            .await
            .expect("the idempotent release path");
    }

    #[tokio::test]
    async fn release_is_idempotent_per_claim() {
        let api = Arc::new(FakeConfigMapApi::default());
        let gate = gate(Arc::clone(&api), "pod-a");
        let claim = gate.acquire("desktop").await.expect("acquire");
        gate.release(claim.clone()).await.expect("release");
        // The release queue re-offers the same claim: the second release
        // succeeds and does not decrement twice.
        gate.release(claim.clone())
            .await
            .expect("idempotent release");
        let entry = api.entry("pod-a").expect("the entry");
        assert_eq!(entry.counts.get("desktop"), None);
        // An unknown claim (never granted by this replica) also succeeds.
        gate.release(SessionClaim::new("interlock:other"))
            .await
            .expect("unknown claim");
        // The gate keeps working after the idempotent releases.
        let claim = gate.acquire("desktop").await.expect("acquire again");
        assert_eq!(api.entry("pod-a").unwrap().counts.get("desktop"), Some(&1));
        gate.release(claim).await.expect("release");
        assert_eq!(api.entry("pod-a").unwrap().counts.get("desktop"), None);
    }

    #[tokio::test]
    async fn a_failed_release_is_retried_without_decrementing_twice() {
        let api = Arc::new(FakeConfigMapApi::default());
        let gate = gate(Arc::clone(&api), "pod-a");
        let claim = gate.acquire("desktop").await.expect("acquire");
        let claim2 = gate.acquire("media").await.expect("acquire");
        // The first release attempt fails (the API is down for one call);
        // the retry re-offers the claim.
        api.fail_gets(1);
        assert!(matches!(
            gate.release(claim.clone()).await,
            Err(GateError::Unavailable(_))
        ));
        gate.release(claim.clone())
            .await
            .expect("the retried release");
        let entry = api.entry("pod-a").expect("the entry");
        // Both counts dropped by exactly one (the retry did not decrement
        // the first claim twice).
        assert_eq!(entry.counts.get("desktop"), None);
        assert_eq!(entry.counts.get("media"), Some(&1));
        gate.release(claim2)
            .await
            .expect("release the second claim");
        assert!(api.entry("pod-a").unwrap().counts.is_empty());
    }

    #[tokio::test]
    async fn two_replicas_share_the_configmap_and_read_each_other() {
        // One shared ConfigMap (the fake), two replicas with their own
        // keys: each writes its own entry and the reader sees the cluster-
        // wide activity.
        let api = Arc::new(FakeConfigMapApi::default());
        let gate_a = gate(Arc::clone(&api), "pod-a");
        let gate_b = gate(Arc::clone(&api), "pod-b");
        let claim_a = gate_a.acquire("desktop").await.expect("acquire A");
        let claim_b = gate_b.acquire("media").await.expect("acquire B");

        assert_eq!(api.entry("pod-a").unwrap().counts.get("desktop"), Some(&1));
        assert_eq!(api.entry("pod-b").unwrap().counts.get("media"), Some(&1));

        // Cluster-wide: both nodes are in use, seen through either replica.
        assert!(in_use(&api, "desktop"));
        assert!(in_use(&api, "media"));
        assert!(in_use(&api, "desktop"));

        // A releases: only `media` stays in use.
        gate_a.release(claim_a).await.expect("release A");
        assert!(!in_use(&api, "desktop"));
        assert!(in_use(&api, "media"));

        // B releases: nothing is in use.
        gate_b.release(claim_b).await.expect("release B");
        assert!(!in_use(&api, "media"));
        assert!(!in_use(&api, "desktop"));
    }

    #[tokio::test]
    async fn concurrent_replica_writes_do_not_lose_entries() {
        // Two replicas writing at the same time: the CAS retries make every
        // write land (no lost update), each key keeps its own count.
        let api = Arc::new(FakeConfigMapApi::default());
        let gate_a = gate(Arc::clone(&api), "pod-a");
        let gate_b = gate(Arc::clone(&api), "pod-b");
        let (a, b) = tokio::join!(gate_a.acquire("desktop"), gate_b.acquire("media"));
        let _claim_a = a.expect("acquire A");
        let _claim_b = b.expect("acquire B");
        assert_eq!(api.entry("pod-a").unwrap().counts.get("desktop"), Some(&1));
        assert_eq!(api.entry("pod-b").unwrap().counts.get("media"), Some(&1));
    }

    #[tokio::test]
    async fn reconcile_rewrites_the_entry_from_the_live_count() {
        let api = Arc::new(FakeConfigMapApi::default());
        let gate = gate(Arc::clone(&api), "pod-a");
        let _claim = gate.acquire("desktop").await.expect("acquire");
        let _claim = gate.acquire("desktop").await.expect("acquire");
        assert_eq!(api.entry("pod-a").unwrap().counts.get("desktop"), Some(&2));
        // The repair: the durable count becomes the live count.
        gate.reconcile("desktop", 1).await.expect("reconcile");
        assert_eq!(api.entry("pod-a").unwrap().counts.get("desktop"), Some(&1));
        gate.reconcile("desktop", 0)
            .await
            .expect("reconcile to zero");
        assert_eq!(api.entry("pod-a").unwrap().counts.get("desktop"), None);
        // Another node's count survives the rewrite (the whole entry is
        // rewritten from the live counts).
        let _claim = gate.acquire("media").await.expect("acquire media");
        gate.reconcile("desktop", 4)
            .await
            .expect("reconcile desktop");
        let entry = api.entry("pod-a").expect("the entry");
        assert_eq!(entry.counts.get("desktop"), Some(&4));
        assert_eq!(entry.counts.get("media"), Some(&1));
    }

    /// An entry in the format of the version without `lastActivity`.
    fn old_entry(count: usize, age: Duration) -> String {
        let heartbeat = now_millis() - age.as_millis() as u64;
        format!(r#"{{"counts":{{"desktop":{count}}},"heartbeat":{heartbeat}}}"#)
    }

    #[test]
    fn the_reader_ignores_stale_counts_but_not_unreadable_entries() {
        let ttl = Duration::from_secs(45);
        let busy = |value: String, idle_after| {
            let data = [
                ("activity.pod-a".to_string(), value),
                ("other".to_string(), "not-json".to_string()),
            ]
            .into();
            busy_reason(&data, "desktop", idle_after, ttl, 0).is_some()
        };
        let none = Duration::ZERO;
        assert!(busy(old_entry(1, none), none));
        assert!(!busy(old_entry(1, ttl), none), "at the TTL it is stale");
        assert!(!busy(old_entry(0, none), none));
        assert!(busy("not-json".to_string(), none));
        // A dead replica's session was activity until its last heartbeat.
        assert!(busy(old_entry(1, ttl), ttl * 2));
        assert!(!busy(old_entry(1, ttl), ttl));
    }

    #[tokio::test]
    async fn the_ttl_expires_a_dead_replicas_entry_cluster_wide() {
        // A short TTL and a slow heartbeat: a replica that stops beating
        // (here: never beats after the first write) expires from the
        // cluster-wide view.
        let api = Arc::new(FakeConfigMapApi::default());
        let interlock = Arc::new(Interlock::new(
            api.clone(),
            "pod-a".to_string(),
            InterlockSettings {
                heartbeat_interval: Duration::from_millis(20),
                entry_ttl: Duration::from_millis(120),
            },
            Arc::default(),
        ));
        let gate = InterlockGate::new(Arc::clone(&interlock));
        let _claim = gate.acquire("desktop").await.expect("acquire");
        assert!(in_use(&api, "desktop"));
        // The entry ages past the TTL (no heartbeat task runs): the reader
        // stops counting it.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !in_use(&api, "desktop"),
            "an expired entry must not hold the node"
        );
    }

    #[tokio::test]
    async fn the_heartbeat_task_keeps_the_entry_fresh() {
        let api = Arc::new(FakeConfigMapApi::default());
        let interlock = Arc::new(Interlock::new(
            api.clone(),
            "pod-a".to_string(),
            fast_settings(),
            Arc::default(),
        ));
        let gate = InterlockGate::new(Arc::clone(&interlock));
        let _claim = gate.acquire("desktop").await.expect("acquire");
        spawn_heartbeat(Arc::clone(&interlock));
        // Outlive the TTL by several heartbeat intervals: the beats keep the
        // entry fresh (without them it would expire, as the previous test
        // shows).
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            in_use(&api, "desktop"),
            "the heartbeat must keep the entry fresh"
        );
        let entry = api.entry("pod-a").expect("the entry");
        assert!(entry.is_fresh(SystemTime::now(), Duration::from_millis(120)));
    }

    #[tokio::test]
    async fn a_first_write_creates_the_configmap() {
        let api = Arc::new(FakeConfigMapApi::default());
        let gate1 = gate(Arc::clone(&api), "pod-a");
        gate1.acquire("desktop").await.expect("acquire");
        assert!(
            api.calls().iter().any(|call| call == "create"),
            "the first write must create the ConfigMap: {:?}",
            api.calls()
        );
        // A create race (another replica created it first) retries via the
        // read-and-replace path.
        let api2 = Arc::new(FakeConfigMapApi::default());
        api2.seed(BTreeMap::new());
        let gate2 = gate(Arc::clone(&api2), "pod-b");
        gate2
            .acquire("desktop")
            .await
            .expect("acquire after the race");
        assert!(
            !api2.calls().iter().any(|call| call == "create"),
            "an existing ConfigMap must not be created: {:?}",
            api2.calls()
        );
    }

    #[tokio::test]
    async fn a_conflicting_heartbeat_never_writes_a_stale_count() {
        // The beat reads, conflicts and backs off; an acquire lands meanwhile.
        // The beat's retry must carry the new count, not the one it began with.
        let api = Arc::new(FakeConfigMapApi::default());
        api.seed(BTreeMap::new());
        let gate = gate(Arc::clone(&api), "pod-a");
        api.conflict_replaces(1);
        let acquire = async {
            while api.count_calls("replace") == 0 {
                tokio::task::yield_now().await;
            }
            gate.acquire("desktop").await
        };
        let (beat, claim) = tokio::join!(gate.interlock().beat(), acquire);
        beat.expect("beat");
        let _claim = claim.expect("acquire");
        assert_eq!(api.entry("pod-a").unwrap().counts.get("desktop"), Some(&1));
        assert_eq!(api.count_calls("replace"), 3);
    }

    #[tokio::test]
    async fn a_reconcile_leaves_the_other_listeners_sessions_counted() {
        let api = Arc::new(FakeConfigMapApi::default());
        let ssh = gate(Arc::clone(&api), "pod-a");
        let other = InterlockGate::new(Arc::clone(ssh.interlock()));
        let _claim = ssh.acquire("desktop").await.expect("acquire");
        // The other listener on the same node has no live session.
        other.reconcile("desktop", 0).await.expect("reconcile");
        assert_eq!(api.entry("pod-a").unwrap().counts.get("desktop"), Some(&1));
    }

    #[tokio::test]
    async fn a_cancelled_acquire_rolls_back() {
        let api = Arc::new(FakeConfigMapApi::default());
        api.seed(BTreeMap::new());
        let gate = gate(Arc::clone(&api), "pod-a");
        // The caller gives up during the conflict backoff.
        api.conflict_replaces(100);
        let result = tokio::time::timeout(Duration::from_millis(10), gate.acquire("desktop")).await;
        assert!(result.is_err());
        assert!(gate.interlock().local_counts().is_empty());
        assert!(gate.interlock().claims.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_kube_client_has_a_tls_provider() {
        // Building the TLS connector fails at runtime, not at compile time,
        // when no rustls crypto provider is enabled.
        let config = kube::Config::new("https://127.0.0.1:1".parse().unwrap());
        kube::Client::try_from(config).expect("the client must build");
    }

    const IDLE_AFTER: Duration = Duration::from_secs(600);

    fn seeded(pairs: &[(&str, &str)]) -> Arc<FakeConfigMapApi> {
        let api = Arc::new(FakeConfigMapApi::default());
        api.seed(
            pairs
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        );
        api
    }

    fn leader(api: &Arc<FakeConfigMapApi>, pod: &str) -> Arc<Interlock> {
        Arc::new(Interlock::new(
            api.clone(),
            pod.to_string(),
            InterlockSettings {
                heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
                entry_ttl: DEFAULT_ENTRY_TTL,
            },
            Arc::default(),
        ))
    }

    fn names(nodes: &[&str]) -> Vec<String> {
        nodes.iter().map(|node| node.to_string()).collect()
    }

    fn state(epoch: u64, phase: NodePhase) -> NodeState {
        NodeState { epoch, phase }
    }

    #[tokio::test]
    async fn a_claim_migrates_the_legacy_keys_and_keeps_everything_else() {
        let records = r#"{"b": [1,  2], "a":"\u00e9"}"#;
        let api = seeded(&[
            ("epoch", "41"),
            ("owner", "python"),
            ("phase", "suspending"),
            ("http_active", "0"),
            ("ssh_active", "3"),
            ("workspace_records", records),
            ("unknown", " x\n"),
        ]);
        let interlock = leader(&api, "pod-a");
        let claimed = interlock.claim(&names(&["a", "b"])).await.unwrap();
        assert_eq!(claimed.anchor, ANCHOR);
        assert_eq!(claimed.nodes["a"], state(42, NodePhase::Suspending));
        assert_eq!(claimed.nodes["b"], state(42, NodePhase::Suspending));
        assert_eq!(claimed.owner.len(), 32);
        assert!(claimed
            .owner
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(claimed.owner, leader(&api, "pod-b").owner);

        interlock
            .transition("a", NodePhase::Suspending, NodePhase::Idle)
            .await
            .unwrap();
        interlock.begin_suspend("a", Duration::ZERO).await.unwrap();
        let data = api.data();
        assert_eq!(data["workspace_records"], records);
        assert_eq!(data["unknown"], " x\n");
        assert_eq!(data["ssh_active"], "3");
        assert_eq!(data["phase"], "suspending");
        assert_eq!(data["node.a"], r#"{"epoch":42,"phase":"suspending"}"#);
    }

    #[tokio::test]
    async fn a_takeover_raises_every_epoch_and_the_high_water_mark() {
        let api = seeded(&[
            ("epoch", "9"),
            ("owner", "other"),
            ("node.a", r#"{"epoch":3,"phase":"idle"}"#),
            ("node.b", r#"{"epoch":9,"phase":"suspending"}"#),
        ]);
        let interlock = leader(&api, "pod-a");
        let nodes = names(&["a", "b", "new"]);
        let claimed = interlock.claim(&nodes).await.unwrap();
        assert_eq!(claimed.nodes["a"], state(10, NodePhase::Idle));
        assert_eq!(claimed.nodes["b"], state(10, NodePhase::Suspending));
        assert_eq!(claimed.nodes["new"], state(10, NodePhase::Idle));
        assert_eq!(api.data()["epoch"], "10");

        // A refresh changes and writes nothing.
        let writes = api.count_calls("replace");
        let again = interlock.claim(&nodes).await.unwrap();
        assert_eq!(again.nodes, claimed.nodes);
        assert_eq!(api.count_calls("replace"), writes);

        assert_eq!(interlock.retire_epoch("b").await.unwrap(), 11);
        assert_eq!(api.data()["epoch"], "11");
        assert_eq!(api.data()["node.b"], r#"{"epoch":11,"phase":"suspending"}"#);
        // A node that stays within the mark leaves it alone.
        interlock.begin_suspend("a", Duration::ZERO).await.unwrap();
        assert_eq!(interlock.retire_epoch("a").await.unwrap(), 11);
        assert_eq!(api.data()["epoch"], "11");
        assert!(matches!(
            interlock.retire_epoch("new").await,
            Err(InterlockError::Busy(_))
        ));
    }

    #[tokio::test]
    async fn an_unfinished_release_blocks_only_its_node() {
        let api = seeded(&[
            ("epoch", "5"),
            ("owner", "other"),
            ("node.a", r#"{"epoch":5,"phase":"releasing"}"#),
            ("node.b", r#"{"epoch":5,"phase":"idle"}"#),
        ]);
        let interlock = leader(&api, "pod-a");
        let nodes = names(&["a", "b"]);
        let claimed = interlock.claim(&nodes).await.unwrap();
        assert_eq!(claimed.nodes["a"], state(5, NodePhase::Releasing));
        assert_eq!(claimed.nodes["b"], state(6, NodePhase::Idle));
        interlock.claim(&nodes).await.unwrap();
        for result in [
            interlock
                .transition("a", NodePhase::Releasing, NodePhase::Idle)
                .await,
            interlock
                .begin_suspend("a", Duration::ZERO)
                .await
                .map(|_| ()),
        ] {
            assert!(matches!(result, Err(InterlockError::Busy(_))), "{result:?}");
        }

        // Our own release of the other node runs through, refreshes included.
        interlock
            .transition("b", NodePhase::Idle, NodePhase::Releasing)
            .await
            .unwrap();
        interlock.claim(&nodes).await.unwrap();
        interlock
            .transition("b", NodePhase::Releasing, NodePhase::Idle)
            .await
            .unwrap();

        // The operator resets the phase: the node gets an epoch of ours.
        api.edit(|data| {
            data.insert(
                "node.a".to_string(),
                r#"{"epoch":5,"phase":"idle"}"#.to_string(),
            );
        });
        let claimed = interlock.claim(&nodes).await.unwrap();
        assert_eq!(claimed.nodes["a"], state(7, NodePhase::Idle));
        interlock.begin_suspend("a", Duration::ZERO).await.unwrap();
    }

    #[tokio::test]
    async fn a_release_python_left_behind_blocks_until_it_is_reset_once() {
        let api = seeded(&[
            ("epoch", "20"),
            ("owner", "python"),
            ("phase", "releasing"),
            ("node.a", r#"{"epoch":5,"phase":"idle"}"#),
        ]);
        let nodes = names(&["a"]);
        let first = leader(&api, "pod-a");
        let claimed = first.claim(&nodes).await.unwrap();
        assert_eq!(claimed.nodes["a"], state(20, NodePhase::Releasing));
        assert!(matches!(
            first.begin_suspend("a", Duration::ZERO).await,
            Err(InterlockError::Busy(_))
        ));
        api.edit(|data| {
            data.insert(
                "node.a".to_string(),
                r#"{"epoch":20,"phase":"idle"}"#.to_string(),
            );
        });
        // The legacy phase is still there, but blocks no one again: neither
        // the next leader nor a node added later.
        let second = leader(&api, "pod-b");
        let claimed = second.claim(&names(&["a", "new"])).await.unwrap();
        assert_eq!(api.data()["phase"], "releasing");
        assert_eq!(claimed.nodes["a"], state(21, NodePhase::Idle));
        assert_eq!(claimed.nodes["new"], state(21, NodePhase::Idle));
    }

    #[tokio::test]
    async fn a_release_of_ours_still_blocks_after_python_ran() {
        let api = seeded(&[
            ("epoch", "20"),
            ("owner", "python"),
            ("phase", "idle"),
            ("node.a", r#"{"epoch":5,"phase":"releasing"}"#),
        ]);
        let claimed = leader(&api, "pod-a").claim(&names(&["a"])).await.unwrap();
        assert_eq!(claimed.nodes["a"], state(20, NodePhase::Releasing));
    }

    #[tokio::test]
    async fn begin_suspend_refuses_recent_activity() {
        let api = seeded(&[]);
        let interlock = leader(&api, "pod-a");
        interlock.claim(&names(&["desktop"])).await.unwrap();
        let refused = |result: Result<NodeState, InterlockError>| {
            assert!(matches!(result, Err(InterlockError::Busy(_))), "{result:?}");
            assert_eq!(api.data()["node.desktop"], r#"{"epoch":1,"phase":"idle"}"#);
        };
        // No activity was ever seen: idle only since the claim.
        refused(interlock.begin_suspend("desktop", IDLE_AFTER).await);
        assert!(!interlock.node_idle("desktop", IDLE_AFTER).await.unwrap());
        assert!(interlock
            .node_idle("desktop", Duration::ZERO)
            .await
            .unwrap());

        // An expired entry still tells the last activity.
        let entry = |seconds_ago: u64| {
            let last = now_millis() - seconds_ago * 1000;
            format!(r#"{{"counts":{{}},"heartbeat":1,"lastActivity":{{"desktop":{last}}}}}"#)
        };
        api.edit(|data| {
            data.insert("activity.pod-b".to_string(), entry(599));
        });
        refused(interlock.begin_suspend("desktop", IDLE_AFTER).await);
        // An unreadable entry counts as active.
        api.edit(|data| {
            data.insert("activity.pod-b".to_string(), entry(601));
            data.insert("activity.pod-c".to_string(), "{".to_string());
        });
        refused(interlock.begin_suspend("desktop", IDLE_AFTER).await);
        assert!(!interlock.node_idle("desktop", IDLE_AFTER).await.unwrap());
        // A request of this replica that no entry shows yet.
        api.edit(|data| {
            data.remove("activity.pod-c");
        });
        interlock.activity.request_started("desktop");
        refused(interlock.begin_suspend("desktop", Duration::ZERO).await);
        interlock.activity.request_finished("desktop");

        interlock
            .begin_suspend("desktop", Duration::ZERO)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_restarted_container_keeps_the_last_activity() {
        let api = seeded(&[]);
        let first = leader(&api, "pod-a");
        first.activity.touch("desktop");
        first.beat().await.unwrap();
        let last = api.entry("pod-a").unwrap().last_activity;
        assert!(last.contains_key("desktop"));

        let restarted = leader(&api, "pod-a");
        restarted.beat().await.unwrap();
        assert_eq!(api.entry("pod-a").unwrap().last_activity, last);
        // Newer activity replaces it.
        std::thread::sleep(Duration::from_millis(2));
        restarted.activity.touch("desktop");
        restarted.beat().await.unwrap();
        assert!(api.entry("pod-a").unwrap().last_activity["desktop"] > last["desktop"]);
    }

    #[tokio::test]
    async fn an_acquire_during_begin_suspend_wins() {
        let api = seeded(&[]);
        let interlock = leader(&api, "pod-a");
        interlock.claim(&names(&["desktop"])).await.unwrap();
        api.interleave(|data| {
            data.insert("activity.pod-b".to_string(), old_entry(1, Duration::ZERO));
        });
        let result = interlock.begin_suspend("desktop", Duration::ZERO).await;
        assert!(matches!(result, Err(InterlockError::Busy(_))), "{result:?}");
        assert_eq!(api.data()["node.desktop"], r#"{"epoch":1,"phase":"idle"}"#);
        assert!(api.data().contains_key("activity.pod-b"));
    }

    #[tokio::test]
    async fn an_acquire_while_suspending_succeeds_and_is_seen_by_the_leader() {
        let api = seeded(&[]);
        let interlock = leader(&api, "pod-a");
        interlock.claim(&names(&["desktop"])).await.unwrap();
        let suspending = interlock
            .begin_suspend("desktop", Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(suspending, state(1, NodePhase::Suspending));
        let gate = InterlockGate::new(leader(&api, "pod-b"));
        let _claim = gate.acquire("desktop").await.expect("never denied");
        assert!(!interlock
            .node_idle("desktop", Duration::ZERO)
            .await
            .unwrap());
        assert_eq!(
            api.data()["node.desktop"],
            r#"{"epoch":1,"phase":"suspending"}"#
        );
    }

    #[tokio::test]
    async fn a_lost_ownership_stops_every_leader_call() {
        let api = seeded(&[]);
        let nodes = names(&["desktop"]);
        let (first, second) = (leader(&api, "pod-a"), leader(&api, "pod-b"));
        assert_eq!(
            first.begin_suspend("desktop", Duration::ZERO).await,
            Err(InterlockError::Lost),
            "nothing was claimed yet"
        );
        first.claim(&nodes).await.unwrap();
        // The takeover lands between the read and the write.
        let owner = second.owner.clone();
        api.interleave(move |data| {
            data.insert("owner".to_string(), owner);
        });
        assert_eq!(
            first.begin_suspend("desktop", Duration::ZERO).await,
            Err(InterlockError::Lost)
        );
        second.claim(&nodes).await.unwrap();
        let before = api.data();
        assert_eq!(
            first
                .transition("desktop", NodePhase::Idle, NodePhase::Releasing)
                .await,
            Err(InterlockError::Lost)
        );
        assert_eq!(
            first.retire_epoch("desktop").await,
            Err(InterlockError::Lost)
        );
        assert_eq!(
            first.node_idle("desktop", Duration::ZERO).await,
            Err(InterlockError::Lost)
        );
        assert_eq!(api.data(), before);

        // Leader again: the claim takes over; the other one learns it from its
        // refresh, which must not take the ownership back.
        let epoch = first.claim(&nodes).await.unwrap().nodes["desktop"].epoch;
        assert!(matches!(
            second.claim(&nodes).await,
            Err(InterlockError::Lost)
        ));
        assert_eq!(api.data()["owner"], first.owner);
        assert_eq!(
            first.claim(&nodes).await.unwrap().nodes["desktop"].epoch,
            epoch
        );
    }

    #[tokio::test]
    async fn a_write_with_a_lost_response_is_not_repeated() {
        let api = seeded(&[]);
        let interlock = leader(&api, "pod-a");
        api.lose_response();
        let claimed = interlock.claim(&names(&["desktop"])).await.unwrap();
        assert_eq!(claimed.nodes["desktop"], state(1, NodePhase::Idle));
        api.lose_response();
        interlock
            .begin_suspend("desktop", Duration::ZERO)
            .await
            .unwrap();
        api.lose_response();
        assert_eq!(interlock.retire_epoch("desktop").await.unwrap(), 2);
        assert_eq!(api.data()["epoch"], "2");
        // A failed write that did not land is decided and written again.
        api.fail_replaces(1);
        assert_eq!(interlock.retire_epoch("desktop").await.unwrap(), 3);

        // The process never saw the outcome of its takeover: no second bump.
        *interlock.lock_leadership() = None;
        let claimed = interlock.claim(&names(&["desktop"])).await.unwrap();
        assert_eq!(claimed.nodes["desktop"], state(3, NodePhase::Suspending));
    }

    #[tokio::test]
    async fn corrupt_state_is_never_overwritten() {
        for (key, value) in [("epoch", "x"), ("phase", "odd"), ("node.desktop", "{}")] {
            let api = seeded(&[(key, value)]);
            let result = leader(&api, "pod-a").claim(&names(&["desktop"])).await;
            assert!(
                matches!(result, Err(InterlockError::Invalid(_))),
                "{key}: {result:?}"
            );
            assert_eq!(api.count_calls("replace"), 0);
        }
    }

    #[tokio::test]
    async fn a_claim_creates_the_configmap_and_prunes_old_entries() {
        let day = PRUNE_AGE;
        let api = Arc::new(FakeConfigMapApi::default());
        let interlock = leader(&api, "pod-a");
        interlock.claim(&names(&["desktop"])).await.unwrap();
        api.edit(|data| {
            data.insert("activity.gone".to_string(), old_entry(1, day));
            data.insert("activity.expired".to_string(), old_entry(1, day / 2));
            data.insert("activity.odd".to_string(), "odd".to_string());
        });
        interlock.claim(&names(&["desktop"])).await.unwrap();
        let data = api.data();
        assert!(!data.contains_key("activity.gone"));
        assert!(data.contains_key("activity.expired"));
        assert!(data.contains_key("activity.odd"));
    }

    #[tokio::test(start_paused = true)]
    async fn new_requests_are_published_before_the_next_heartbeat() {
        let api = seeded(&[]);
        let interlock = leader(&api, "pod-a");
        spawn_heartbeat(Arc::clone(&interlock));
        let wait = |millis| tokio::time::sleep(Duration::from_millis(millis));
        wait(3000).await;
        assert_eq!(api.count_calls("replace"), 0);
        // A burst becomes one write.
        for _ in 0..50 {
            interlock.activity.request_started("desktop");
        }
        wait(10).await;
        let entry = api.entry("pod-a").expect("published at once");
        assert_eq!(entry.counts["desktop"], 50);
        assert!(entry.last_activity.contains_key("desktop"));
        assert_eq!(api.count_calls("replace"), 1);

        // Published activity is recent: more of it waits for the heartbeat.
        interlock.activity.touch("desktop");
        wait(5000).await;
        assert_eq!(api.count_calls("replace"), 1);
        // The published activity is older than the interval: publish at once.
        interlock
            .activity
            .published("desktop", UNIX_EPOCH, Duration::ZERO);
        interlock.activity.touch("desktop");
        wait(10).await;
        assert_eq!(api.count_calls("replace"), 2);
    }

    #[tokio::test]
    async fn a_replace_keeps_the_metadata_of_the_configmap() {
        use axum::{extract::State, routing::get, Json, Router};
        use serde_json::{json, Value};

        let stored = Arc::new(StdMutex::new(json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {
                "name": "shared", "namespace": "ns", "uid": ANCHOR, "resourceVersion": "7",
                "labels": {"app": "x"}, "annotations": {"tracking": "y"},
            },
            "data": {"keep": "me"},
        })));
        let app = Router::new()
            .route(
                "/api/v1/namespaces/ns/configmaps/shared",
                get(|State(stored): State<Arc<StdMutex<Value>>>| async move {
                    Json(stored.lock().unwrap().clone())
                })
                .put(
                    |State(stored): State<Arc<StdMutex<Value>>>, Json(body): Json<Value>| async move {
                        *stored.lock().unwrap() = body.clone();
                        Json(body)
                    },
                ),
            )
            .with_state(Arc::clone(&stored));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let client = kube::Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
        let api = kube_api::KubeConfigMapApi::new(client, "ns".to_string(), "shared".to_string());
        cas_write(&api, |data| {
            data.insert("new".to_string(), "value".to_string());
        })
        .await
        .unwrap();
        let written = stored.lock().unwrap().clone();
        assert_eq!(written["metadata"]["labels"], json!({"app": "x"}));
        assert_eq!(written["metadata"]["annotations"], json!({"tracking": "y"}));
        assert_eq!(written["metadata"]["resourceVersion"], "7");
        assert_eq!(written["data"], json!({"keep": "me", "new": "value"}));
    }
}
