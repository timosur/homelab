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
//! stops treating its sessions as active. The reader function
//! [`entry_in_use`] answers "is node X in use cluster-wide": any fresh entry
//! with a count for X greater than zero.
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

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};

use crate::gate::{jittered_backoff, GateError, SessionClaim, SessionGate};

/// The default ConfigMap name: one interlock per namespace.
pub const DEFAULT_CONFIGMAP_NAME: &str = "wol-proxy-interlock";
/// How often a replica refreshes the heartbeat of its entry.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// How long an entry counts: entries older than the TTL are ignored by
/// readers (a replica that died stops refreshing its heartbeat).
pub const DEFAULT_ENTRY_TTL: Duration = Duration::from_secs(45);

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
}

impl ActivityEntry {
    /// A fresh entry with `counts`.
    pub fn new(counts: BTreeMap<String, usize>) -> ActivityEntry {
        ActivityEntry {
            counts,
            heartbeat: now_millis(),
        }
    }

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

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// The ConfigMap state as seen by a reader.
#[derive(Debug, Clone)]
pub struct ConfigMapState {
    /// The ConfigMap data (the `activity.*` keys and anything else).
    pub data: BTreeMap<String, String>,
    /// The `resourceVersion` of the ConfigMap (the compare-and-swap anchor).
    pub resource_version: String,
}

/// Why a ConfigMap API call failed:
/// - [`Conflict`](ConfigMapApiError::Conflict) is a compare-and-swap conflict
///   (the ConfigMap changed underneath — another replica wrote in between);
///   the caller re-reads and retries.
/// - [`Unavailable`](ConfigMapApiError::Unavailable) is any other failure (the
///   API is unreachable or the call was rejected): transient, and the gate
///   surfaces it as [`GateError::Unavailable`] — never a silent success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigMapApiError {
    Conflict,
    Unavailable(String),
}

impl std::fmt::Display for ConfigMapApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigMapApiError::Conflict => {
                write!(f, "the interlock configmap changed underneath us")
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
    fn get(&self) -> BoxFuture<'static, Result<Option<ConfigMapState>, ConfigMapApiError>>;
    /// Create the ConfigMap with `data`; fails with [`Conflict`] when it
    /// already exists (another replica won the race).
    fn create(
        &self,
        data: BTreeMap<String, String>,
    ) -> BoxFuture<'static, Result<(), ConfigMapApiError>>;
    /// Replace the ConfigMap with `data` only when its `resourceVersion`
    /// still matches the given one; fails with [`Conflict`] when it changed
    /// underneath.
    fn replace(
        &self,
        resource_version: &str,
        data: BTreeMap<String, String>,
    ) -> BoxFuture<'static, Result<(), ConfigMapApiError>>;
}

/// How many times a conflicting write retries before it gives up (the bound:
/// a ConfigMap that keeps changing must not stall the gate forever).
const CAS_MAX_RETRIES: usize = 5;
/// The initial and maximum backoff between CAS retries (±20% jitter).
const CAS_BASE_DELAY: Duration = Duration::from_millis(50);
const CAS_MAX_DELAY: Duration = Duration::from_millis(400);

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
            Ok(Some(state)) => {
                let mut data = state.data;
                update(&mut data);
                api.replace(&state.resource_version, data).await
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

/// Whether `node` is in use cluster-wide: any fresh `activity.*` entry with a
/// count for `node` greater than zero. Stale entries (heartbeat older than
/// the TTL) and malformed values are ignored — a dead replica's entry must
/// not block the cluster forever, and one corrupt value must not hide the
/// others.
// The coordinator (a later stage) and the reader tests call this; the binary
// build reaches it only through `Interlock::node_in_use`.
#[allow(dead_code)]
pub fn entry_in_use(
    data: &BTreeMap<String, String>,
    node: &str,
    ttl: Duration,
    now: SystemTime,
) -> bool {
    data.iter()
        .filter(|(key, _)| key.starts_with("activity."))
        .filter_map(|(_, value)| serde_json::from_str::<ActivityEntry>(value).ok())
        .filter(|entry| entry.is_fresh(now, ttl))
        .any(|entry| entry.counts.get(node).copied().unwrap_or(0) > 0)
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
}

impl Interlock {
    pub fn new(
        api: Arc<dyn ConfigMapApi>,
        pod_name: String,
        settings: InterlockSettings,
    ) -> Interlock {
        Interlock {
            api,
            pod_name,
            settings,
            counts: StdMutex::new(BTreeMap::new()),
            next_gate: AtomicU64::new(0),
            claims: StdMutex::new(HashMap::new()),
        }
    }

    /// This replica's ConfigMap key.
    fn key(&self) -> String {
        format!("activity.{}", self.pod_name)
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

    /// This replica's entry (the live counts and a fresh heartbeat),
    /// serialized.
    fn entry_json(&self) -> String {
        let counts = self.counts_per_node();
        // The entry is a plain struct: serialization cannot fail.
        serde_json::to_string(&ActivityEntry::new(counts))
            .expect("the activity entry is always serializable")
    }

    /// Write this replica's entry (counts + heartbeat) with compare-and-swap.
    async fn write_entry(&self) -> Result<(), ConfigMapApiError> {
        let key = self.key();
        // Serialized after each read, not once up front: a retry must carry the
        // current counts, or it would overwrite a newer write with stale ones.
        cas_write(self.api.as_ref(), |data| {
            data.insert(key.clone(), self.entry_json());
        })
        .await
    }

    /// Refresh the heartbeat of this replica's entry (no count change). A
    /// replica that cannot write lets its entry expire: readers then stop
    /// counting its sessions (the TTL).
    pub async fn beat(&self) -> Result<(), ConfigMapApiError> {
        self.write_entry().await
    }

    /// Whether `node` is in use cluster-wide: any fresh entry (including this
    /// replica's own) with a count for `node` greater than zero.
    // The coordinator (a later stage) gates its suspends on this.
    #[allow(dead_code)]
    pub async fn node_in_use(&self, node: &str) -> Result<bool, ConfigMapApiError> {
        match self.api.get().await {
            Ok(Some(state)) => Ok(entry_in_use(
                &state.data,
                node,
                self.settings.entry_ttl,
                SystemTime::now(),
            )),
            Ok(None) => Ok(false),
            Err(err) => Err(err),
        }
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
/// `heartbeat_interval`. It has no shutdown on purpose: sessions still drain
/// after the shutdown signal and must stay counted until the process exits.
/// A failed beat is logged and the next one retries; each beat is bounded so
/// a hung call cannot let the entry of a busy replica expire.
pub fn spawn_heartbeat(interlock: Arc<Interlock>) -> tokio::task::JoinHandle<()> {
    let interval = interlock.settings.heartbeat_interval;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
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
    use super::{BTreeMap, ConfigMapApi, ConfigMapApiError, ConfigMapState};
    use futures_util::future::BoxFuture;
    use k8s_openapi::api::core::v1::ConfigMap;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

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

    fn map_error(err: kube::Error) -> ConfigMapApiError {
        match err {
            // A compare-and-swap conflict: the ConfigMap exists (create) or
            // changed underneath (replace).
            kube::Error::Api(api) if api.code == 409 => ConfigMapApiError::Conflict,
            other => ConfigMapApiError::Unavailable(other.to_string()),
        }
    }

    impl ConfigMapApi for KubeConfigMapApi {
        fn get(&self) -> BoxFuture<'static, Result<Option<ConfigMapState>, ConfigMapApiError>> {
            let api = self.api();
            let name = self.name.clone();
            Box::pin(async move {
                match api.get(&name).await {
                    Ok(configmap) => Ok(Some(ConfigMapState {
                        data: configmap.data.unwrap_or_default(),
                        resource_version: configmap.metadata.resource_version.unwrap_or_default(),
                    })),
                    // A missing ConfigMap is not an error: the first write
                    // creates it.
                    Err(kube::Error::Api(api_err)) if api_err.code == 404 => Ok(None),
                    Err(err) => Err(map_error(err)),
                }
            })
        }

        fn create(
            &self,
            data: BTreeMap<String, String>,
        ) -> BoxFuture<'static, Result<(), ConfigMapApiError>> {
            let api = self.api();
            let name = self.name.clone();
            let namespace = self.namespace.clone();
            Box::pin(async move {
                let configmap = ConfigMap {
                    metadata: ObjectMeta {
                        name: Some(name),
                        namespace: Some(namespace),
                        ..Default::default()
                    },
                    data: Some(data),
                    binary_data: None,
                    immutable: None,
                };
                api.create(&kube::api::PostParams::default(), &configmap)
                    .await
                    .map(|_| ())
                    .map_err(map_error)
            })
        }

        fn replace(
            &self,
            resource_version: &str,
            data: BTreeMap<String, String>,
        ) -> BoxFuture<'static, Result<(), ConfigMapApiError>> {
            let api = self.api();
            let name = self.name.clone();
            let namespace = self.namespace.clone();
            let resource_version = resource_version.to_string();
            Box::pin(async move {
                let configmap = ConfigMap {
                    metadata: ObjectMeta {
                        name: Some(name.clone()),
                        namespace: Some(namespace),
                        resource_version: Some(resource_version),
                        ..Default::default()
                    },
                    data: Some(data),
                    binary_data: None,
                    immutable: None,
                };
                api.replace(&name, &kube::api::PostParams::default(), &configmap)
                    .await
                    .map(|_| ())
                    .map_err(map_error)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ConfigMap API fake: the tests steer the stored data and script
    /// the failures and conflicts; every call is recorded.
    #[derive(Default)]
    struct FakeConfigMapApi {
        /// The stored `(data, resourceVersion)`.
        state: StdMutex<Option<(BTreeMap<String, String>, u64)>>,
        /// The next N `get` calls fail with `Unavailable`.
        fail_gets: StdMutex<usize>,
        /// The next N `replace` calls fail with `Unavailable`.
        fail_replaces: StdMutex<usize>,
        /// The next N `replace` calls fail with `Conflict`.
        conflict_replaces: StdMutex<usize>,
        /// Every call, in order: `"get"`, `"create"`, `"replace:<rv>"`.
        calls: StdMutex<Vec<String>>,
    }

    impl FakeConfigMapApi {
        fn seed(&self, data: BTreeMap<String, String>) {
            *self.state.lock().unwrap() = Some((data, 1));
        }

        fn fail_gets(&self, count: usize) {
            *self.fail_gets.lock().unwrap() = count;
        }

        fn fail_replaces(&self, count: usize) {
            *self.fail_replaces.lock().unwrap() = count;
        }

        fn conflict_replaces(&self, count: usize) {
            *self.conflict_replaces.lock().unwrap() = count;
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn count_calls(&self, prefix: &str) -> usize {
            self.calls()
                .iter()
                .filter(|call| call.starts_with(prefix))
                .count()
        }

        fn data(&self) -> BTreeMap<String, String> {
            self.state
                .lock()
                .unwrap()
                .as_ref()
                .map(|(data, _)| data.clone())
                .unwrap_or_default()
        }

        /// The stored entry of `pod`, parsed.
        fn entry(&self, pod: &str) -> Option<ActivityEntry> {
            self.data()
                .get(&format!("activity.{pod}"))
                .and_then(|value| serde_json::from_str(value).ok())
        }
    }

    impl ConfigMapApi for FakeConfigMapApi {
        fn get(&self) -> BoxFuture<'static, Result<Option<ConfigMapState>, ConfigMapApiError>> {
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
                Ok(state.map(|(data, version)| ConfigMapState {
                    data,
                    resource_version: version.to_string(),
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
            resource_version: &str,
            data: BTreeMap<String, String>,
        ) -> BoxFuture<'static, Result<(), ConfigMapApiError>> {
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
            Box::pin(async { Ok(()) })
        }
    }

    fn fast_settings() -> InterlockSettings {
        InterlockSettings {
            heartbeat_interval: Duration::from_millis(20),
            entry_ttl: Duration::from_millis(120),
        }
    }

    fn gate(api: Arc<FakeConfigMapApi>, pod: &str) -> InterlockGate {
        let interlock = Arc::new(Interlock::new(api, pod.to_string(), fast_settings()));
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
        assert!(gate_a.interlock().node_in_use("desktop").await.unwrap());
        assert!(gate_a.interlock().node_in_use("media").await.unwrap());
        assert!(gate_b.interlock().node_in_use("desktop").await.unwrap());

        // A releases: only `media` stays in use.
        gate_a.release(claim_a).await.expect("release A");
        assert!(!gate_b.interlock().node_in_use("desktop").await.unwrap());
        assert!(gate_b.interlock().node_in_use("media").await.unwrap());

        // B releases: nothing is in use.
        gate_b.release(claim_b).await.expect("release B");
        assert!(!gate_a.interlock().node_in_use("media").await.unwrap());
        assert!(!gate_b.interlock().node_in_use("desktop").await.unwrap());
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

    #[test]
    fn stale_entries_are_ignored_by_the_reader() {
        let now = SystemTime::now();
        let ttl = Duration::from_secs(45);
        let mut data = BTreeMap::new();
        // A fresh entry with a session: the node is in use.
        data.insert(
            "activity.pod-a".to_string(),
            serde_json::to_string(&ActivityEntry {
                counts: [("desktop".to_string(), 1usize)].into(),
                heartbeat: now_millis(),
            })
            .unwrap(),
        );
        assert!(entry_in_use(&data, "desktop", ttl, now));
        // The same entry, older than the TTL: ignored.
        data.insert(
            "activity.pod-a".to_string(),
            serde_json::to_string(&ActivityEntry {
                counts: [("desktop".to_string(), 1usize)].into(),
                heartbeat: now_millis() - ttl.as_millis() as u64 - 1,
            })
            .unwrap(),
        );
        assert!(
            !entry_in_use(&data, "desktop", ttl, now),
            "an entry older than the TTL must be ignored"
        );
        // An entry exactly at the TTL boundary is stale (older than the TTL).
        data.insert(
            "activity.pod-a".to_string(),
            serde_json::to_string(&ActivityEntry {
                counts: [("desktop".to_string(), 1usize)].into(),
                heartbeat: now_millis() - ttl.as_millis() as u64,
            })
            .unwrap(),
        );
        assert!(!entry_in_use(&data, "desktop", ttl, now));
        // A zero count never blocks; a malformed value is ignored; a foreign
        // key is ignored.
        data.insert(
            "activity.pod-a".to_string(),
            serde_json::to_string(&ActivityEntry {
                counts: [("desktop".to_string(), 0usize)].into(),
                heartbeat: now_millis(),
            })
            .unwrap(),
        );
        data.insert("activity.pod-b".to_string(), "not-json".to_string());
        data.insert("other".to_string(), "not-json".to_string());
        assert!(!entry_in_use(&data, "desktop", ttl, now));
        assert!(!entry_in_use(&data, "media", ttl, now));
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
        ));
        let gate = InterlockGate::new(Arc::clone(&interlock));
        let _claim = gate.acquire("desktop").await.expect("acquire");
        assert!(interlock.node_in_use("desktop").await.unwrap());
        // The entry ages past the TTL (no heartbeat task runs): the reader
        // stops counting it.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !interlock.node_in_use("desktop").await.unwrap(),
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
        ));
        let gate = InterlockGate::new(Arc::clone(&interlock));
        let _claim = gate.acquire("desktop").await.expect("acquire");
        spawn_heartbeat(Arc::clone(&interlock));
        // Outlive the TTL by several heartbeat intervals: the beats keep the
        // entry fresh (without them it would expire, as the previous test
        // shows).
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            interlock.node_in_use("desktop").await.unwrap(),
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
}
