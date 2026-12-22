//! Lease-based leader election (stage 4).
//!
//! Exactly one replica of the deployment runs the power coordinator. The
//! election is a Kubernetes [`Lease`](k8s_openapi::api::coordination::v1::Lease)
//! heartbeat: the leader holds the lease `wol-proxy-coordinator` (configurable)
//! in `POD_NAMESPACE` under its `POD_NAME` identity and renews it every
//! [`DEFAULT_RENEW_INTERVAL`]; a lease whose renew time plus its duration lies
//! in the past is expired and may be taken over.
//!
//! The module exposes a `watch::Receiver<bool>` "is leader". The safety rule:
//! a failed renew past the lease deadline steps the replica down (the watch
//! value goes `false`) *before* any takeover attempt — past the deadline the
//! lease may already belong to another replica, so this replica must stop
//! acting as leader immediately instead of racing for the lease first.
//!
//! The Lease API is behind the small [`LeaseApi`] trait (get / create /
//! replace with resourceVersion), so the acquire / renew / lose /
//! takeover-of-expired-lease logic is unit-tested with a fake and needs no
//! cluster. [`KubeLeaseApi`] is the production implementation on `kube`.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::future::BoxFuture;

/// The default Lease name: one coordinator per namespace.
pub const DEFAULT_LEASE_NAME: &str = "wol-proxy-coordinator";
/// How long a held Lease stays valid without a renew.
pub const DEFAULT_LEASE_DURATION: Duration = Duration::from_secs(15);
/// How often the leader renews its Lease.
pub const DEFAULT_RENEW_INTERVAL: Duration = Duration::from_secs(5);
/// How often a non-leader retries the acquisition.
pub const DEFAULT_RETRY_PERIOD: Duration = Duration::from_secs(2);

/// The election timings and the Lease name.
#[derive(Debug, Clone)]
pub struct LeaderElectionSettings {
    /// The Lease name (the namespace comes from the environment).
    pub lease_name: String,
    /// Lease duration: a Lease older than this (renew time + duration) is
    /// expired and may be taken over.
    pub lease_duration: Duration,
    /// Renew interval of the leader.
    pub renew_interval: Duration,
    /// Retry period of a non-leader.
    pub retry_period: Duration,
}

impl Default for LeaderElectionSettings {
    fn default() -> LeaderElectionSettings {
        LeaderElectionSettings {
            lease_name: DEFAULT_LEASE_NAME.to_string(),
            lease_duration: DEFAULT_LEASE_DURATION,
            renew_interval: DEFAULT_RENEW_INTERVAL,
            retry_period: DEFAULT_RETRY_PERIOD,
        }
    }
}

/// One observed Lease, reduced to what the election needs.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaseRecord {
    /// The identity holding the Lease (the `POD_NAME` of the leader).
    pub holder: String,
    /// The Lease duration recorded on the Lease.
    pub lease_duration: Duration,
    /// When the holder last renewed (the expiry is renew time + duration).
    pub renew_time: SystemTime,
    /// The Kubernetes resourceVersion of the Lease (the compare-and-swap
    /// anchor of a create or replace).
    pub resource_version: String,
}

impl LeaseRecord {
    /// Whether the Lease may have been taken over: the renew time plus the
    /// lease duration lies in the past.
    pub fn expired(&self, now: SystemTime) -> bool {
        match self.renew_time.checked_add(self.lease_duration) {
            Some(deadline) => now >= deadline,
            None => true,
        }
    }
}

/// Why a Lease API call failed:
/// - [`Conflict`](LeaseApiError::Conflict) is a compare-and-swap conflict
///   (the Lease changed underneath us — another replica took or renewed it);
///   the caller re-reads and retries.
/// - [`Unavailable`](LeaseApiError::Unavailable) is any other failure (the
///   API is unreachable or the call was rejected): transient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseApiError {
    Conflict,
    Unavailable(String),
}

impl std::fmt::Display for LeaseApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LeaseApiError::Conflict => write!(f, "the lease changed underneath us"),
            LeaseApiError::Unavailable(reason) => {
                write!(f, "the lease API is unavailable: {reason}")
            }
        }
    }
}

impl std::error::Error for LeaseApiError {}

/// The Lease API surface the election needs, behind a trait so the
/// acquire / renew / lose / takeover logic is unit-tested with a fake and
/// needs no cluster.
///
/// - [`get`](LeaseApi::get) reads the current Lease (`None` when it does not
///   exist).
/// - [`create`](LeaseApi::create) creates the Lease held by `holder` for
///   `lease_duration`; it fails with [`Conflict`] when the Lease already
///   exists (another replica won the race).
/// - [`replace`](LeaseApi::replace) writes the Lease held by `holder` for
///   `lease_duration` only when its resourceVersion still matches the given
///   one; it fails with [`Conflict`] when the Lease changed underneath.
///
/// Implementations stamp the renew (and, on create, the acquire) time.
pub trait LeaseApi: Send + Sync + 'static {
    fn get(&self) -> BoxFuture<'static, Result<Option<LeaseRecord>, LeaseApiError>>;
    fn create(
        &self,
        holder: &str,
        lease_duration: Duration,
    ) -> BoxFuture<'static, Result<(), LeaseApiError>>;
    fn replace(
        &self,
        holder: &str,
        lease_duration: Duration,
        resource_version: &str,
    ) -> BoxFuture<'static, Result<(), LeaseApiError>>;
}

/// The outcome of one renew attempt of the leader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenewOutcome {
    /// The Lease was renewed; the new deadline is the renew time plus the
    /// lease duration.
    Renewed(SystemTime),
    /// The Lease is gone or held by another replica: leadership is lost.
    Lost,
    /// The renew could not be completed (the API is unavailable or the
    /// compare-and-swap kept conflicting): the deadline check decides.
    Failed,
}

/// The lease-based leader election.
pub struct LeaderElection {
    api: Arc<dyn LeaseApi>,
    identity: String,
    settings: LeaderElectionSettings,
}

impl LeaderElection {
    pub fn new(
        api: Arc<dyn LeaseApi>,
        identity: String,
        settings: LeaderElectionSettings,
    ) -> LeaderElection {
        LeaderElection {
            api,
            identity,
            settings,
        }
    }

    /// Run the election until `shutdown` fires, publishing the leadership
    /// state on `tx`. Returns when the shutdown signal fires; the value goes
    /// `false` on the way out (a shutting-down replica is not a leader).
    pub async fn run(
        self,
        mut shutdown: tokio::sync::broadcast::Receiver<()>,
        tx: tokio::sync::watch::Sender<bool>,
    ) {
        let mut leader = false;
        // The deadline of the Lease this replica believes it holds: the last
        // successful renew (or takeover) plus the lease duration. Past it the
        // Lease may belong to another replica.
        let mut deadline: Option<SystemTime> = None;
        // How long to wait before the next step: the renew interval while the
        // renewals succeed, the retry period after a failed one (the next
        // renew gets a fresh chance sooner).
        let mut delay = self.settings.renew_interval;
        loop {
            if !leader {
                tokio::select! {
                    _ = tokio::time::sleep(self.settings.retry_period) => {}
                    _ = shutdown.recv() => break,
                }
                // The acquisition reads the Lease before every write and
                // every write compare-and-swaps on the observed
                // resourceVersion, so while the API is down it never writes
                // blindly: it can neither create nor replace a Lease it has
                // not seen.
                if self.try_acquire().await {
                    leader = true;
                    deadline = Some(SystemTime::now() + self.settings.lease_duration);
                    delay = self.settings.renew_interval;
                    tx.send_replace(true);
                }
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = shutdown.recv() => break,
            }
            match self.renew().await {
                RenewOutcome::Renewed(new_deadline) => {
                    deadline = Some(new_deadline);
                    delay = self.settings.renew_interval;
                }
                RenewOutcome::Lost => {
                    leader = false;
                    deadline = None;
                    // Another replica took the Lease (or deleted it): stand
                    // down at once and try to acquire again on the next
                    // period.
                    tx.send_replace(false);
                }
                RenewOutcome::Failed => {
                    // A failed renew: keep the leadership only while the
                    // Lease cannot have been taken yet. Past the deadline
                    // step down *before* any takeover attempt — the Lease may
                    // already belong to another replica, and acting as leader
                    // past that point is unsafe.
                    let past_deadline =
                        deadline.is_some_and(|deadline| SystemTime::now() >= deadline);
                    if past_deadline {
                        leader = false;
                        deadline = None;
                        tx.send_replace(false);
                    } else {
                        // Still within the deadline: retry the renew sooner
                        // than the interval.
                        delay = self.settings.retry_period;
                    }
                }
            }
        }
        // A replica that shuts down is not a leader; the Lease expires on its
        // own (no other replica may take it before the deadline).
        tx.send_replace(false);
    }

    /// Try to become (or become again) the leader: create the Lease when it
    /// is absent, take it over when it is expired, renew it when it is still
    /// ours. A Lease held by another replica and still fresh is never stolen.
    async fn try_acquire(&self) -> bool {
        let record = match self.api.get().await {
            Ok(record) => record,
            Err(_) => return false,
        };
        let now = SystemTime::now();
        match record {
            None => matches!(
                self.api
                    .create(&self.identity, self.settings.lease_duration)
                    .await,
                Ok(())
            ),
            // The Lease is still ours (e.g. after a step-down past the
            // deadline): nobody else could have taken it without replacing
            // it, so renewing renews the leadership. The compare-and-swap on
            // the resourceVersion keeps a Lease another replica grabbed in
            // between from being taken over unnoticed.
            Some(record) if record.holder == self.identity => self.take_over(&record).await,
            // Takeover of an expired Lease: the compare-and-swap on the
            // observed resourceVersion loses the race cleanly when another
            // replica took it first.
            Some(record) if record.expired(now) => self.take_over(&record).await,
            Some(_) => false,
        }
    }

    /// Replace the Lease with the one observed, taking it over for this
    /// replica (the takeover of an expired Lease and the renew-after-step-down
    /// share the compare-and-swap on the observed resourceVersion).
    async fn take_over(&self, record: &LeaseRecord) -> bool {
        matches!(
            self.api
                .replace(
                    &self.identity,
                    self.settings.lease_duration,
                    &record.resource_version,
                )
                .await,
            Ok(())
        )
    }

    /// Renew the held Lease.
    async fn renew(&self) -> RenewOutcome {
        let record = match self.api.get().await {
            Ok(Some(record)) => record,
            // The Lease is gone (deleted): the leadership ended.
            Ok(None) => return RenewOutcome::Lost,
            Err(_) => return RenewOutcome::Failed,
        };
        if record.holder != self.identity {
            return RenewOutcome::Lost;
        }
        match self
            .api
            .replace(
                &self.identity,
                self.settings.lease_duration,
                &record.resource_version,
            )
            .await
        {
            Ok(()) => RenewOutcome::Renewed(SystemTime::now() + self.settings.lease_duration),
            // The compare-and-swap conflicted: the Lease changed underneath.
            // Re-read it — when it is still ours the conflict was benign (a
            // bystander touched the metadata), otherwise the leadership is
            // lost.
            Err(LeaseApiError::Conflict) => match self.api.get().await {
                Ok(Some(record)) if record.holder == self.identity => {
                    RenewOutcome::Renewed(SystemTime::now() + self.settings.lease_duration)
                }
                Ok(Some(_)) | Ok(None) => RenewOutcome::Lost,
                Err(_) => RenewOutcome::Failed,
            },
            Err(LeaseApiError::Unavailable(_)) => RenewOutcome::Failed,
        }
    }
}

/// Spawn the election: the task publishes the leadership state on a `watch`
/// channel; the returned receiver is the "is leader" signal the coordinator
/// (a later stage) gates on. The task ends when `shutdown` fires.
pub fn spawn(
    election: LeaderElection,
    shutdown: tokio::sync::broadcast::Receiver<()>,
) -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        election.run(shutdown, tx).await;
    });
    rx
}

/// The production [`LeaseApi`] on `kube`: a Lease in one namespace under one
/// name.
pub mod kube_api {
    use super::{Duration, LeaseApi, LeaseApiError, LeaseRecord};
    use futures_util::future::BoxFuture;
    use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{MicroTime, ObjectMeta};
    use std::time::SystemTime;

    /// A [`LeaseApi`] backed by the Kubernetes Lease API.
    pub struct KubeLeaseApi {
        client: kube::Client,
        namespace: String,
        lease_name: String,
    }

    impl KubeLeaseApi {
        pub fn new(client: kube::Client, namespace: String, lease_name: String) -> KubeLeaseApi {
            KubeLeaseApi {
                client,
                namespace,
                lease_name,
            }
        }

        fn api(&self) -> kube::Api<Lease> {
            kube::Api::namespaced(self.client.clone(), &self.namespace)
        }

        fn spec(
            holder: &str,
            lease_duration: Duration,
            acquire: bool,
        ) -> Result<LeaseSpec, LeaseApiError> {
            let now = micro_now()?;
            Ok(LeaseSpec {
                holder_identity: Some(holder.to_string()),
                lease_duration_seconds: Some(
                    i32::try_from(lease_duration.as_secs()).unwrap_or(i32::MAX),
                ),
                acquire_time: acquire.then_some(now.clone()),
                renew_time: Some(now),
                ..Default::default()
            })
        }
    }

    /// The renew (and acquire) timestamp. `MicroTime` carries a
    /// [`k8s_openapi::jiff`] timestamp; converting the system clock can only
    /// fail on a broken clock (outside the timestamp range), which reads as
    /// an unavailable API rather than a panic.
    fn micro_now() -> Result<MicroTime, LeaseApiError> {
        let timestamp =
            k8s_openapi::jiff::Timestamp::try_from(SystemTime::now()).map_err(|err| {
                LeaseApiError::Unavailable(format!("the system clock is unusable: {err}"))
            })?;
        Ok(MicroTime::from(timestamp))
    }

    fn map_error(err: kube::Error) -> LeaseApiError {
        match err {
            // A compare-and-swap conflict: the Lease exists (create) or
            // changed underneath (replace).
            kube::Error::Api(api) if api.code == 409 => LeaseApiError::Conflict,
            other => LeaseApiError::Unavailable(other.to_string()),
        }
    }

    fn record_of(lease: Lease) -> Option<LeaseRecord> {
        let spec = lease.spec?;
        let renew_time = spec.renew_time.map(|renew| SystemTime::from(renew.0))?;
        Some(LeaseRecord {
            holder: spec.holder_identity.unwrap_or_default(),
            lease_duration: Duration::from_secs(
                spec.lease_duration_seconds.unwrap_or(0).max(0) as u64
            ),
            renew_time,
            resource_version: lease.metadata.resource_version.unwrap_or_default(),
        })
    }

    impl LeaseApi for KubeLeaseApi {
        fn get(&self) -> BoxFuture<'static, Result<Option<LeaseRecord>, LeaseApiError>> {
            let api = self.api();
            let name = self.lease_name.clone();
            Box::pin(async move {
                match api.get(&name).await {
                    Ok(lease) => Ok(record_of(lease)),
                    // A missing Lease is not an error: the election creates it.
                    Err(kube::Error::Api(api)) if api.code == 404 => Ok(None),
                    Err(err) => Err(map_error(err)),
                }
            })
        }

        fn create(
            &self,
            holder: &str,
            lease_duration: Duration,
        ) -> BoxFuture<'static, Result<(), LeaseApiError>> {
            let api = self.api();
            let name = self.lease_name.clone();
            let namespace = self.namespace.clone();
            Box::pin(async move {
                let lease = Lease {
                    metadata: ObjectMeta {
                        name: Some(name),
                        namespace: Some(namespace),
                        ..Default::default()
                    },
                    spec: Some(Self::spec(holder, lease_duration, true)?),
                    status: None,
                };
                api.create(&kube::api::PostParams::default(), &lease)
                    .await
                    .map(|_| ())
                    .map_err(map_error)
            })
        }

        fn replace(
            &self,
            holder: &str,
            lease_duration: Duration,
            resource_version: &str,
        ) -> BoxFuture<'static, Result<(), LeaseApiError>> {
            let api = self.api();
            let name = self.lease_name.clone();
            let namespace = self.namespace.clone();
            let resource_version = resource_version.to_string();
            Box::pin(async move {
                let lease = Lease {
                    metadata: ObjectMeta {
                        name: Some(name),
                        namespace: Some(namespace),
                        resource_version: Some(resource_version),
                        ..Default::default()
                    },
                    spec: Some(Self::spec(holder, lease_duration, false)?),
                    status: None,
                };
                api.replace(&name, &kube::api::PostParams::default(), &lease)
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
    use std::sync::Mutex as StdMutex;

    /// A Lease in the fake: holder, duration, how long ago it was renewed and
    /// the current resourceVersion.
    #[derive(Clone)]
    struct FakeLease {
        holder: String,
        lease_duration: Duration,
        renew_age: Duration,
        resource_version: u64,
    }

    /// The Lease API fake: the tests steer the stored Lease and script the
    /// failures; every call is recorded for the ordering assertions.
    #[derive(Default)]
    struct FakeLeaseApi {
        lease: StdMutex<Option<FakeLease>>,
        /// The next N `get` calls fail with `Unavailable`.
        fail_gets: StdMutex<usize>,
        /// The next N `replace` calls fail with `Conflict`.
        conflict_replaces: StdMutex<usize>,
        /// The next N `create` calls fail with `Conflict`.
        conflict_creates: StdMutex<usize>,
        /// When set, a conflicting `replace` also hands the Lease over to
        /// this holder (the competitor won the race the conflict reports).
        hand_over_on_conflict: StdMutex<Option<String>>,
        /// Every call, in order: `"get"`, `"create"`, `"replace:<rv>"`.
        calls: StdMutex<Vec<String>>,
        /// How many replaces succeeded (the renew counter).
        replaced: StdMutex<usize>,
    }

    impl FakeLeaseApi {
        fn record(&self, call: &str) {
            self.calls.lock().unwrap().push(call.to_string());
        }

        fn seed(&self, holder: &str, lease_duration: Duration, renew_age: Duration) {
            *self.lease.lock().unwrap() = Some(FakeLease {
                holder: holder.to_string(),
                lease_duration,
                renew_age,
                resource_version: 1,
            });
        }

        fn fail_gets(&self, count: usize) {
            *self.fail_gets.lock().unwrap() = count;
        }

        fn conflict_replaces(&self, count: usize) {
            *self.conflict_replaces.lock().unwrap() = count;
        }

        fn conflict_creates(&self, count: usize) {
            *self.conflict_creates.lock().unwrap() = count;
        }

        fn hand_over_on_conflict(&self, holder: &str) {
            *self.hand_over_on_conflict.lock().unwrap() = Some(holder.to_string());
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn replaced(&self) -> usize {
            *self.replaced.lock().unwrap()
        }

        fn holder(&self) -> Option<String> {
            self.lease
                .lock()
                .unwrap()
                .as_ref()
                .map(|lease| lease.holder.clone())
        }

        /// Take the lease over for another replica (simulating a competitor
        /// that renewed recently).
        fn hand_over(&self, holder: &str) {
            let mut lease = self.lease.lock().unwrap();
            if let Some(lease) = lease.as_mut() {
                lease.holder = holder.to_string();
                lease.renew_age = Duration::ZERO;
                lease.resource_version += 1;
            }
        }
    }

    impl LeaseApi for FakeLeaseApi {
        fn get(&self) -> BoxFuture<'static, Result<Option<LeaseRecord>, LeaseApiError>> {
            self.record("get");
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
                    Err(LeaseApiError::Unavailable(
                        "the fake API is down".to_string(),
                    ))
                });
            }
            let lease = self.lease.lock().unwrap().clone();
            Box::pin(async move {
                Ok(lease.map(|lease| LeaseRecord {
                    holder: lease.holder,
                    lease_duration: lease.lease_duration,
                    renew_time: SystemTime::now() - lease.renew_age,
                    resource_version: lease.resource_version.to_string(),
                }))
            })
        }

        fn create(
            &self,
            holder: &str,
            lease_duration: Duration,
        ) -> BoxFuture<'static, Result<(), LeaseApiError>> {
            self.record("create");
            let conflict = {
                let mut pending = self.conflict_creates.lock().unwrap();
                if *pending > 0 {
                    *pending -= 1;
                    true
                } else {
                    false
                }
            };
            if conflict {
                return Box::pin(async { Err(LeaseApiError::Conflict) });
            }
            // A create only lands when the Lease is absent (the natural 409).
            let mut lease = self.lease.lock().unwrap();
            if lease.is_some() {
                return Box::pin(async { Err(LeaseApiError::Conflict) });
            }
            *lease = Some(FakeLease {
                holder: holder.to_string(),
                lease_duration,
                renew_age: Duration::ZERO,
                resource_version: 1,
            });
            Box::pin(async { Ok(()) })
        }

        fn replace(
            &self,
            holder: &str,
            lease_duration: Duration,
            resource_version: &str,
        ) -> BoxFuture<'static, Result<(), LeaseApiError>> {
            self.record(format!("replace:{resource_version}"));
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
                // The scripted conflict may also report the moment a
                // competitor took the Lease over.
                if let Some(holder) = self.hand_over_on_conflict.lock().unwrap().take() {
                    self.hand_over(&holder);
                }
                return Box::pin(async { Err(LeaseApiError::Conflict) });
            }
            let mut lease = self.lease.lock().unwrap();
            // The natural compare-and-swap: the replace only lands when the
            // resourceVersion still matches.
            if !lease
                .as_ref()
                .is_some_and(|lease| lease.resource_version.to_string() == resource_version)
            {
                return Box::pin(async { Err(LeaseApiError::Conflict) });
            }
            let next_version = lease.as_ref().map_or(1, |lease| lease.resource_version + 1);
            *lease = Some(FakeLease {
                holder: holder.to_string(),
                lease_duration,
                renew_age: Duration::ZERO,
                resource_version: next_version,
            });
            drop(lease);
            *self.replaced.lock().unwrap() += 1;
            Box::pin(async { Ok(()) })
        }
    }

    fn fast_settings() -> LeaderElectionSettings {
        LeaderElectionSettings {
            lease_name: "test-lease".to_string(),
            lease_duration: Duration::from_millis(300),
            renew_interval: Duration::from_millis(60),
            retry_period: Duration::from_millis(20),
        }
    }

    /// Poll `condition` until it holds, bounded by the retry budget.
    async fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..400 {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    }

    fn election(api: Arc<FakeLeaseApi>) -> LeaderElection {
        LeaderElection::new(api, "replica-a".to_string(), fast_settings())
    }

    fn spawn_election(
        api: Arc<FakeLeaseApi>,
    ) -> (
        tokio::sync::watch::Receiver<bool>,
        tokio::sync::broadcast::Sender<()>,
    ) {
        let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
        let rx = spawn(election(api), shutdown_rx);
        (rx, shutdown_tx)
    }

    #[tokio::test]
    async fn the_election_creates_the_lease_when_it_is_absent() {
        let api = Arc::new(FakeLeaseApi::default());
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        assert!(
            !*rx.borrow_and_update(),
            "a fresh election does not start as leader"
        );
        assert!(
            wait_for(|| *rx.borrow_and_update()).await,
            "the election must acquire the absent lease"
        );
        assert_eq!(api.holder().as_deref(), Some("replica-a"));
        assert!(
            api.calls().iter().any(|call| call == "create"),
            "the acquire must create the lease: {:?}",
            api.calls()
        );
    }

    #[tokio::test]
    async fn a_fresh_lease_of_another_replica_is_never_stolen() {
        let api = Arc::new(FakeLeaseApi::default());
        // A lease held by another replica, renewed just now.
        api.seed("replica-b", Duration::from_secs(15), Duration::ZERO);
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        // Let several retry periods pass: the election must stay out.
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !*rx.borrow_and_update(),
            "a fresh foreign lease blocks the acquisition"
        );
        assert!(
            !api.calls()
                .iter()
                .any(|call| call.starts_with("replace") || call == "create"),
            "a fresh foreign lease must not be touched: {:?}",
            api.calls()
        );
    }

    #[tokio::test]
    async fn an_expired_lease_is_taken_over_with_its_resource_version() {
        let api = Arc::new(FakeLeaseApi::default());
        // An expired lease of another replica (renewed long ago).
        api.seed(
            "replica-b",
            Duration::from_millis(100),
            Duration::from_secs(30),
        );
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        assert!(
            wait_for(|| *rx.borrow_and_update()).await,
            "an expired lease must be taken over"
        );
        assert_eq!(api.holder().as_deref(), Some("replica-a"));
        // The takeover replaced the lease at the resourceVersion it observed.
        assert!(
            api.calls().iter().any(|call| call == "replace:1"),
            "the takeover must compare-and-swap on the observed version: {:?}",
            api.calls()
        );
    }

    #[tokio::test]
    async fn a_lose_race_on_takeover_stays_out() {
        // Another replica grabs the expired lease first (the replace
        // conflicts and reports the new holder): the conflicting takeover
        // must not make this replica the leader, and the fresh foreign lease
        // blocks the next attempts too.
        let api = Arc::new(FakeLeaseApi::default());
        api.seed(
            "replica-b",
            Duration::from_millis(100),
            Duration::from_secs(30),
        );
        api.conflict_replaces(1);
        api.hand_over_on_conflict("replica-b");
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !*rx.borrow_and_update(),
            "a lost takeover race must not grant leadership"
        );
        assert_eq!(api.holder().as_deref(), Some("replica-b"));
    }

    #[tokio::test]
    async fn the_leader_renews_and_keeps_leadership() {
        let api = Arc::new(FakeLeaseApi::default());
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        assert!(wait_for(|| *rx.borrow_and_update()).await);
        // Several renew intervals pass: the renewals keep the leadership.
        let before = api.replaced();
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            api.replaced() > before,
            "the leader must renew the lease: {:?}",
            api.calls()
        );
        assert!(
            *rx.borrow_and_update(),
            "the renewals must keep the leadership"
        );
    }

    #[tokio::test]
    async fn leadership_is_lost_when_another_replica_takes_the_lease() {
        let api = Arc::new(FakeLeaseApi::default());
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        assert!(wait_for(|| *rx.borrow_and_update()).await);
        // A competitor takes the lease over with a fresh renew.
        api.hand_over("replica-b");
        assert!(
            wait_for(|| !*rx.borrow_and_update()).await,
            "the next renew must notice the foreign holder and step down"
        );
        assert_eq!(api.holder().as_deref(), Some("replica-b"));
    }

    #[tokio::test]
    async fn a_failed_renew_past_the_deadline_steps_down_before_any_takeover() {
        let api = Arc::new(FakeLeaseApi::default());
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        assert!(wait_for(|| *rx.borrow_and_update()).await);
        // The API goes down right after the leadership started: the renewals
        // fail, and once the lease deadline (the last successful renew plus
        // the lease duration) passes, the replica must step down — before any
        // takeover attempt.
        api.fail_gets(1000);
        assert!(
            wait_for(|| !*rx.borrow_and_update()).await,
            "a failed renew past the deadline must step the replica down"
        );
        // From the step-down on, only reads may follow: while the API is
        // down the election must never create or replace a Lease it has not
        // seen (a blind takeover could steal a Lease another replica took).
        let from = api.calls().len();
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let after = &api.calls()[from..];
        assert!(
            after.iter().all(|call| call == "get"),
            "the step-down must precede every takeover attempt: {after:?}"
        );
        assert!(
            !*rx.borrow_and_update(),
            "the replica stays down while the API is down"
        );
    }

    #[tokio::test]
    async fn a_failed_renew_within_the_deadline_keeps_the_leadership() {
        let api = Arc::new(FakeLeaseApi::default());
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        assert!(wait_for(|| *rx.borrow_and_update()).await);
        // One failed renew while the lease deadline has not passed yet: the
        // replica keeps the leadership and retries sooner.
        api.fail_gets(1);
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            *rx.borrow_and_update(),
            "a transient renew failure within the deadline must not step down"
        );
    }

    #[tokio::test]
    async fn a_renew_conflict_rechecks_ownership_and_stays_leader_when_it_is_still_ours() {
        let api = Arc::new(FakeLeaseApi::default());
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        assert!(wait_for(|| *rx.borrow_and_update()).await);
        // The next replace conflicts (a bystander bumped the resourceVersion)
        // but the lease is still ours: the re-read renews and the leadership
        // stays.
        api.conflict_replaces(1);
        let before = api.replaced();
        assert!(
            wait_for(|| api.replaced() > before + 1).await,
            "the re-read after the conflict must renew: {:?}",
            api.calls()
        );
        assert!(
            *rx.borrow_and_update(),
            "a benign conflict must not end the leadership"
        );
    }

    #[tokio::test]
    async fn a_renew_conflict_with_a_foreign_holder_loses_the_leadership() {
        let api = Arc::new(FakeLeaseApi::default());
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        assert!(wait_for(|| *rx.borrow_and_update()).await);
        // The renew's replace conflicts and the conflict reports the moment a
        // competitor took the Lease over: the re-read shows a foreign holder
        // and the leadership is lost.
        api.conflict_replaces(1);
        api.hand_over_on_conflict("replica-b");
        assert!(
            wait_for(|| !*rx.borrow_and_update()).await,
            "a conflicting renew with a foreign holder must step down"
        );
        assert_eq!(api.holder().as_deref(), Some("replica-b"));
    }

    #[tokio::test]
    async fn a_create_conflict_retries_on_the_next_period() {
        let api = Arc::new(FakeLeaseApi::default());
        // Another replica creates the lease first (the create conflicts).
        api.conflict_creates(1);
        let (mut rx, _shutdown) = spawn_election(Arc::clone(&api));
        assert!(
            wait_for(|| *rx.borrow_and_update()).await,
            "after the create conflict the next attempt must succeed"
        );
        let creates = api.calls().iter().filter(|call| *call == "create").count();
        assert!(
            creates >= 2,
            "the conflicting create must be retried: {:?}",
            api.calls()
        );
    }

    #[tokio::test]
    async fn the_shutdown_ends_the_election_and_clears_the_leadership() {
        let api = Arc::new(FakeLeaseApi::default());
        let (mut rx, shutdown) = spawn_election(Arc::clone(&api));
        assert!(wait_for(|| *rx.borrow_and_update()).await);
        drop(shutdown);
        // The task ends on the shutdown signal and the value goes false.
        assert!(
            tokio::time::timeout(Duration::from_secs(2), rx.changed())
                .await
                .is_ok(),
            "the shutdown must wake the receiver"
        );
        assert!(!*rx.borrow_and_update());
    }

    #[test]
    fn an_lease_expires_at_renew_time_plus_its_duration() {
        let now = SystemTime::now();
        let fresh = LeaseRecord {
            holder: "a".to_string(),
            lease_duration: Duration::from_secs(15),
            renew_time: now,
            resource_version: "1".to_string(),
        };
        assert!(!fresh.expired(now));
        assert!(!fresh.expired(now + Duration::from_secs(14)));
        assert!(fresh.expired(now + Duration::from_secs(15)));
        let stale = LeaseRecord {
            renew_time: now - Duration::from_secs(16),
            ..fresh
        };
        assert!(stale.expired(now));
    }
}
