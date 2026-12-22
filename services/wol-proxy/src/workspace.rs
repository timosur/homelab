//! Task-workspace reservations and the gate release of the Dark Factory
//! sandboxes (stage 5).
//!
//! A sandbox pod starts with a scheduling gate. The coordinator removes it
//! once the worker nodes are up; before that, the task's claim is reserved
//! for exactly that pod in the interlock ConfigMap. The admission webhook
//! (see [`crate::admission`]) checks the same records, so a pod that never
//! got a reservation can neither lose its gate nor be bound.
//!
//! Every doubt is an error, and every error keeps the gate closed.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use k8s_openapi::api::core::v1::ConfigMap;
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, Visitor};
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::coordinator::GateRelease;
use crate::gate::jittered_backoff;
use crate::interlock::{
    ConfigMapApi, ConfigMapApiError, CAS_BASE_DELAY, CAS_MAX_DELAY, CAS_MAX_RETRIES,
};

pub const GATE: &str = "dark-factory.home.timosur.com/desktop-awake";
pub const RELEASE_TOKEN: &str = "dark-factory.home.timosur.com/release-token";

/// The ConfigMap key with the reservations, in the format of the Python proxy.
const RECORDS_KEY: &str = "workspace_records";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// No gate is opened later than this after the start of a release: far more than
/// many pods need while the API answers.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(60);

/// The `admission` section of the configuration.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdmissionSettings {
    pub listen: String,
    pub namespace: String,
    pub instance: String,
    pub storage_class: String,
    /// The only user that may delete a task claim; empty: nobody.
    pub delete_actor: String,
    /// The worker nodes by their name in this configuration. The first one is
    /// the gate node: its interlock entry carries the release phase.
    pub nodes: Vec<String>,
    pub cert_path: String,
    pub key_path: String,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ApiError {
    /// The API server answered with this HTTP status.
    #[error("Kubernetes API status {0}: {1}")]
    Status(u16, String),
    /// No usable answer: a request may still have been applied.
    #[error("Kubernetes API request failed: {0}")]
    Other(String),
}

/// Raw access to the Kubernetes API; paths include the query string.
/// Implementations must not retry a patch: the answer to a retry says nothing
/// about the first request.
pub trait KubeApi: Send + Sync + 'static {
    fn get(&self, path: &str) -> BoxFuture<'static, Result<Value, ApiError>>;
    /// Send a JSON patch.
    fn patch(&self, path: &str, patch: Value) -> BoxFuture<'static, Result<(), ApiError>>;
}

/// The interlock ConfigMap as the reservations see it.
pub trait ReservationStore: Send + Sync + 'static {
    fn read(&self) -> BoxFuture<'static, Result<ConfigMap, ApiError>>;
    /// Replace it with an edited copy of what `read` returned, if its
    /// `resourceVersion` is still current; a conflict is
    /// `ApiError::Status(409, _)`.
    fn write(&self, configmap: ConfigMap) -> BoxFuture<'static, Result<(), ApiError>>;
}

impl From<ConfigMapApiError> for ApiError {
    fn from(err: ConfigMapApiError) -> ApiError {
        match err {
            ConfigMapApiError::Conflict => ApiError::Status(409, err.to_string()),
            ConfigMapApiError::Status(code, message) => ApiError::Status(code, message),
            ConfigMapApiError::Unavailable(reason) => ApiError::Other(reason),
        }
    }
}

impl<T: ConfigMapApi> ReservationStore for T {
    fn read(&self) -> BoxFuture<'static, Result<ConfigMap, ApiError>> {
        let call = self.get();
        Box::pin(async move {
            call.await?
                .ok_or_else(|| ApiError::Status(404, "the interlock does not exist".to_string()))
        })
    }

    fn write(&self, configmap: ConfigMap) -> BoxFuture<'static, Result<(), ApiError>> {
        let call = self.replace(configmap);
        Box::pin(async move { Ok(call.await?) })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseError {
    /// At least one gate stays closed because the previous pod of its
    /// workspace still exists; every other gate is released. Try again later.
    #[error("previous workspace pod still exists")]
    Busy,
    /// At least one gate stays closed because of its own pod or workspace;
    /// every other gate is released.
    #[error("cannot release {0}")]
    PodRejected(String),
    /// The whole release definitely stopped: no gate request is in flight.
    #[error("gate release rejected: {0}")]
    Rejected(String),
    /// A gate request may still be applied: the `releasing` phase must stay.
    #[error("gate release outcome is uncertain: {0}")]
    Uncertain(String),
}

impl ReleaseError {
    fn from_patch(err: ApiError) -> ReleaseError {
        match err {
            ApiError::Status(code, _)
                if (400..500).contains(&code) && code != 408 && code != 429 =>
            {
                ReleaseError::PodRejected(err.to_string())
            }
            _ => ReleaseError::Uncertain(err.to_string()),
        }
    }
}

// --- JSON helpers -------------------------------------------------------

static NULL: Value = Value::Null;

/// An optional object field: absent reads as empty (`get` on null finds
/// nothing), any other type than an object (also null) is `None`.
pub(crate) fn optional_object<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value.get(key) {
        None => Some(&NULL),
        Some(field) => field.is_object().then_some(field),
    }
}

/// An optional list of objects: absent is empty, anything malformed is `None`.
pub(crate) fn optional_list<'a>(value: &'a Value, key: &str) -> Option<&'a [Value]> {
    match value.get(key) {
        None => Some(&[]),
        Some(field) => field
            .as_array()
            .filter(|items| items.iter().all(Value::is_object))
            .map(Vec::as_slice),
    }
}

pub(crate) fn non_empty<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|text| !text.is_empty())
}

pub(crate) fn field_is(value: &Value, key: &str, expected: &str) -> bool {
    value.get(key).is_some_and(|field| field == expected)
}

/// A field that is set to anything but null, false, zero or an empty value.
pub(crate) fn is_set(value: &Value, key: &str) -> bool {
    match value.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
    }
}

pub(crate) fn has_gate(gates: &[Value]) -> bool {
    gates.iter().any(|gate| field_is(gate, "name", GATE))
}

/// A JSON object without duplicate keys; serde_json would keep the last one.
struct UniqueMap<V>(BTreeMap<String, V>);

impl<'de, V: Deserialize<'de>> Deserialize<'de> for UniqueMap<V> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueVisitor<V>(std::marker::PhantomData<V>);
        impl<'de, V: Deserialize<'de>> Visitor<'de> for UniqueVisitor<V> {
            type Value = UniqueMap<V>;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("an object with unique keys")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut map = BTreeMap::new();
                while let Some((key, value)) = access.next_entry()? {
                    if map.insert(key, value).is_some() {
                        return Err(A::Error::custom("duplicate key"));
                    }
                }
                Ok(UniqueMap(map))
            }
        }
        deserializer.deserialize_map(UniqueVisitor(std::marker::PhantomData))
    }
}

/// Percent-encode one path segment or query value.
fn quote(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

async fn timed<T>(call: BoxFuture<'static, Result<T, ApiError>>) -> Result<T, ApiError> {
    tokio::time::timeout(CALL_TIMEOUT, call)
        .await
        .unwrap_or_else(|_| Err(ApiError::Other("timed out".to_string())))
}

// --- Identity checks ----------------------------------------------------

/// The security context required for a managed task workspace.
pub(crate) fn workspace_security(spec: &Value, allow_missing_policy: bool) -> bool {
    let is_1000 = |value: &Value, key: &str| value.get(key).and_then(Value::as_i64) == Some(1000);
    let Some(context) = spec.get("securityContext").filter(|c| c.is_object()) else {
        return false;
    };
    if !["runAsUser", "runAsGroup", "fsGroup"]
        .iter()
        .all(|field| is_1000(context, field))
        || context.get("runAsNonRoot") != Some(&Value::Bool(true))
    {
        return false;
    }
    let policy_ok = match context.get("fsGroupChangePolicy") {
        None | Some(Value::Null) => allow_missing_policy,
        Some(policy) => policy == "OnRootMismatch",
    };
    if !policy_ok {
        return false;
    }
    // Container-level user and group settings override the pod-level defaults.
    for field in ["containers", "initContainers", "ephemeralContainers"] {
        let Some(containers) = optional_list(spec, field) else {
            return false;
        };
        for container in containers {
            let security = match container.get("securityContext") {
                None | Some(Value::Null) => continue,
                Some(security) if security.is_object() => security,
                Some(_) => return false,
            };
            if ["runAsUser", "runAsGroup"]
                .iter()
                .any(|key| security.get(key).is_some() && !is_1000(security, key))
                || security
                    .get("runAsNonRoot")
                    .is_some_and(|flag| flag != &Value::Bool(true))
            {
                return false;
            }
        }
    }
    true
}

/// The name and uid of a live object in `namespace`.
fn object_identity<'a>(meta: &'a Value, namespace: &str) -> Result<(&'a str, &'a str), String> {
    match (non_empty(meta, "name"), non_empty(meta, "uid")) {
        (Some(name), Some(uid))
            if field_is(meta, "namespace", namespace) && !is_set(meta, "deletionTimestamp") =>
        {
            Ok((name, uid))
        }
        _ => Err("invalid workspace object identity".to_string()),
    }
}

fn labels_match(meta: &Value, instance: &str, task_key: &str) -> Result<(), String> {
    let labels = meta.get("labels").unwrap_or(&NULL);
    if field_is(labels, "app.kubernetes.io/managed-by", "dark-factory")
        && field_is(labels, "dark-factory.io/instance", instance)
        && field_is(labels, "dark-factory.io/task-key", task_key)
    {
        Ok(())
    } else {
        Err("workspace labels do not match".to_string())
    }
}

fn sandbox_volumes(spec: &Value) -> Result<&[Value], String> {
    let volumes = spec
        .get("volumes")
        .and_then(|_| optional_list(spec, "volumes"))
        .ok_or("sandbox volumes are invalid")?;
    for volume in volumes.iter().filter_map(Value::as_object) {
        let mut sources = volume.iter().filter(|(key, _)| *key != "name");
        let (Some((kind, source)), None) = (sources.next(), sources.next()) else {
            return Err("sandbox volume source is ambiguous".to_string());
        };
        if !["persistentVolumeClaim", "image", "emptyDir", "csi"].contains(&kind.as_str())
            || !source.is_object()
        {
            return Err("sandbox volume source is unsupported".to_string());
        }
        if kind == "csi"
            && (!field_is(source, "driver", "csi.cert-manager.io")
                || source.get("readOnly") != Some(&Value::Bool(true)))
        {
            return Err("sandbox CSI volume is not the read-only certificate volume".to_string());
        }
    }
    Ok(volumes)
}

/// The volumes, the name and the uid of a valid sandbox pod.
type SandboxPod<'a> = (&'a [Value], &'a str, &'a str);

/// Validate the sandbox pod itself.
fn sandbox_pod<'a>(
    pod: &'a Value,
    settings: &AdmissionSettings,
    task_key: &str,
) -> Result<SandboxPod<'a>, String> {
    let (Some(meta), Some(spec)) = (
        pod.get("metadata").filter(|meta| meta.is_object()),
        pod.get("spec").filter(|spec| spec.is_object()),
    ) else {
        return Err("incomplete workspace objects".to_string());
    };
    if !workspace_security(spec, false) {
        return Err("sandbox workspace security context is incompatible".to_string());
    }
    let (name, uid) = object_identity(meta, &settings.namespace)?;
    labels_match(meta, &settings.instance, task_key)?;
    Ok((sandbox_volumes(spec)?, name, uid))
}

/// True for a valid sandbox whose task-data is an emptyDir and that mounts no
/// claim (Dark Factory chats). It has no shared workspace to reserve.
fn ephemeral_workspace(
    pod: &Value,
    settings: &AdmissionSettings,
    task_key: &str,
) -> Result<bool, String> {
    let volumes = pod.get("spec").and_then(|spec| spec.get("volumes"));
    let Some(volumes) = volumes.and_then(Value::as_array) else {
        return Ok(false);
    };
    if volumes
        .iter()
        .any(|volume| volume.get("persistentVolumeClaim").is_some())
    {
        return Ok(false);
    }
    let (volumes, _, _) = sandbox_pod(pod, settings, task_key)?;
    let mut data = volumes
        .iter()
        .filter(|volume| field_is(volume, "name", "task-data"));
    // `sandbox_volumes` guarantees exactly one source per volume.
    match (data.next(), data.next()) {
        (Some(volume), None) if volume.get("emptyDir").is_some() => Ok(true),
        _ => Err("sandbox without a claim must use an emptyDir task-data volume".to_string()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    claim_name: String,
    claim_uid: String,
    pod_name: String,
    pod_uid: String,
}

/// Validate a persisted sandbox pod and its single task claim.
fn workspace_identity(
    pod: &Value,
    claim: &Value,
    settings: &AdmissionSettings,
) -> Result<Identity, String> {
    let (Some(claim_meta), Some(claim_spec)) = (
        claim.get("metadata").filter(|meta| meta.is_object()),
        claim.get("spec").filter(|spec| spec.is_object()),
    ) else {
        return Err("incomplete workspace objects".to_string());
    };
    let (claim_name, claim_uid) = object_identity(claim_meta, &settings.namespace)?;
    let task_key = claim_meta
        .get("labels")
        .and_then(|labels| non_empty(labels, "dark-factory.io/task-key"))
        .filter(|key| key.is_ascii() && claim_name == format!("task-{}", key.to_ascii_lowercase()))
        .ok_or("invalid workspace task identity")?;
    labels_match(claim_meta, &settings.instance, task_key)?;
    if !field_is(claim_spec, "storageClassName", &settings.storage_class)
        || claim_spec.get("accessModes") != Some(&json!(["ReadWriteOncePod"]))
    {
        return Err("workspace claim is incompatible".to_string());
    }
    let (volumes, pod_name, pod_uid) = sandbox_pod(pod, settings, task_key)?;
    let mut claims = volumes
        .iter()
        .filter(|volume| volume.get("persistentVolumeClaim").is_some());
    match (claims.next(), claims.next()) {
        (Some(volume), None)
            if field_is(volume, "name", "task-data")
                && field_is(&volume["persistentVolumeClaim"], "claimName", claim_name) => {}
        _ => return Err("sandbox must reference exactly its own task claim".to_string()),
    }
    Ok(Identity {
        claim_name: claim_name.to_string(),
        claim_uid: claim_uid.to_string(),
        pod_name: pod_name.to_string(),
        pod_uid: pod_uid.to_string(),
    })
}

/// Task keys are `<PROJECT>-<n>`; chats use `<PROJECT>-<n>-CHAT`. Equals the
/// pattern `[A-Z][A-Z0-9]{1,9}-[1-9][0-9]{0,19}(-CHAT)?`.
fn valid_task_key(key: &str) -> bool {
    let Some((project, number)) = key.strip_suffix("-CHAT").unwrap_or(key).split_once('-') else {
        return false;
    };
    (2..=10).contains(&project.len())
        && project.starts_with(|c: char| c.is_ascii_uppercase())
        && project
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && (1..=20).contains(&number.len())
        && !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit())
}

// --- Reservation records ------------------------------------------------

/// `claim_uid`, `pod_name`, `pod_uid` and `possible_nodes` of one claim.
type Record = BTreeMap<String, Value>;

fn distinct_names<'a>(names: impl Iterator<Item = Option<&'a str>>) -> bool {
    let mut seen = HashSet::new();
    let mut names = names.peekable();
    names.peek().is_some()
        && names.all(|name| name.is_some_and(|name| !name.is_empty() && seen.insert(name)))
}

fn valid_record(record: &Record) -> bool {
    record.len() == 4
        && ["claim_uid", "pod_name", "pod_uid"].iter().all(|key| {
            record
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
        })
        && record
            .get("possible_nodes")
            .and_then(Value::as_array)
            .is_some_and(|nodes| distinct_names(nodes.iter().map(Value::as_str)))
}

fn parse_records(state: &ConfigMap) -> Result<BTreeMap<String, Record>, String> {
    let raw = state
        .data
        .as_ref()
        .and_then(|data| data.get(RECORDS_KEY))
        .ok_or("workspace reservation state is missing")?;
    let records: UniqueMap<UniqueMap<Value>> = serde_json::from_str(raw)
        .map_err(|err| format!("workspace reservation state is invalid: {err}"))?;
    let records: BTreeMap<String, Record> = records
        .0
        .into_iter()
        .map(|(claim, record)| (claim, record.0))
        .collect();
    if records
        .iter()
        .any(|(claim, record)| claim.is_empty() || !valid_record(record))
    {
        return Err("workspace reservation state is invalid".to_string());
    }
    Ok(records)
}

// --- The gate -----------------------------------------------------------

/// All Kubernetes checks behind the admission webhook, and the gate release.
pub struct SandboxGate {
    kube: Arc<dyn KubeApi>,
    store: Arc<dyn ReservationStore>,
    settings: AdmissionSettings,
    /// The Kubernetes names of `settings.nodes`: what bindings target and the
    /// reservations record.
    kubernetes_nodes: Vec<String>,
}

impl SandboxGate {
    pub fn new(
        kube: Arc<dyn KubeApi>,
        store: Arc<dyn ReservationStore>,
        settings: AdmissionSettings,
        kubernetes_nodes: Vec<String>,
    ) -> Result<SandboxGate, String> {
        if [
            &settings.namespace,
            &settings.instance,
            &settings.storage_class,
        ]
        .iter()
        .any(|value| value.is_empty())
        {
            return Err("workspace admission context is required".to_string());
        }
        if ![&settings.nodes, &kubernetes_nodes]
            .iter()
            .all(|nodes| distinct_names(nodes.iter().map(|node| Some(node.as_str()))))
        {
            return Err("sandbox worker nodes must be nonempty and distinct".to_string());
        }
        Ok(SandboxGate {
            kube,
            store,
            settings,
            kubernetes_nodes,
        })
    }

    pub fn settings(&self) -> &AdmissionSettings {
        &self.settings
    }

    pub fn kubernetes_nodes(&self) -> &[String] {
        &self.kubernetes_nodes
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        timed(self.kube.get(path))
            .await
            .map_err(|err| err.to_string())
    }

    fn namespaced(&self, resource: &str) -> String {
        format!(
            "/api/v1/namespaces/{}/{resource}",
            quote(&self.settings.namespace)
        )
    }

    fn pod_path(&self, name: &str) -> String {
        format!("{}/{}", self.namespaced("pods"), quote(name))
    }

    /// A complete pod list; `query` is empty or starts with `?`.
    async fn pods(&self, query: &str) -> Result<Vec<Value>, String> {
        let mut list = self
            .get(&format!("{}{query}", self.namespaced("pods")))
            .await?;
        let complete =
            optional_object(&list, "metadata").is_some_and(|meta| !is_set(meta, "continue"));
        match list.get_mut("items").map(Value::take) {
            Some(Value::Array(items)) if complete => Ok(items),
            _ => Err("incomplete Kubernetes pod list".to_string()),
        }
    }

    async fn factory_pods(&self) -> Result<Vec<Value>, String> {
        let selector = format!("dark-factory.io/instance={}", self.settings.instance);
        self.pods(&format!("?labelSelector={}", quote(&selector)))
            .await
    }

    /// Refuse power actions if either admission configuration is missing or
    /// would let a request through when the webhook is down.
    pub async fn verify_admission(&self) -> Result<(), String> {
        type Rules = &'static [(&'static str, &'static [&'static str])];
        const MUTATING: Rules = &[
            ("pods", &["CREATE"]),
            ("persistentvolumeclaims", &["CREATE", "UPDATE"]),
        ];
        const VALIDATING: Rules = &[
            ("pods", &["CREATE", "UPDATE"]),
            ("pods/binding", &["CREATE"]),
            ("bindings", &["CREATE"]),
            ("persistentvolumeclaims", &["CREATE", "UPDATE", "DELETE"]),
        ];
        for (resource, path, required) in [
            ("mutatingwebhookconfigurations", "/mutate", MUTATING),
            ("validatingwebhookconfigurations", "/validate", VALIDATING),
        ] {
            let configuration = self
                .get(&format!(
                    "/apis/admissionregistration.k8s.io/v1/{resource}/dark-factory-sandbox-gate"
                ))
                .await?;
            let hook = match configuration.get("webhooks").and_then(Value::as_array) {
                Some(hooks) if hooks.len() == 1 && hooks[0].is_object() => &hooks[0],
                _ => return Err("unexpected sandbox admission configuration".to_string()),
            };
            if !self.fail_closed(hook, path) {
                return Err("sandbox admission is not fail-closed".to_string());
            }
            let rules = optional_list(hook, "rules").ok_or("invalid sandbox admission rules")?;
            for (name, operations) in required {
                if !rules.iter().any(|rule| rule_covers(rule, name, operations)) {
                    return Err("sandbox admission rule is missing".to_string());
                }
            }
        }
        Ok(())
    }

    fn fail_closed(&self, hook: &Value, path: &str) -> bool {
        let selector = hook.get("namespaceSelector").unwrap_or(&NULL);
        let client = hook.get("clientConfig").unwrap_or(&NULL);
        let service = client.get("service").unwrap_or(&NULL);
        let every_object = match hook.get("objectSelector") {
            None | Some(Value::Null) => true,
            Some(value) => *value == json!({}) || *value == json!({"matchLabels": {}}),
        };
        hook.get("failurePolicy")
            .is_none_or(|policy| policy == "Fail")
            && !is_set(hook, "matchConditions")
            && every_object
            && selector.get("matchLabels")
                == Some(&json!({"kubernetes.io/metadata.name": self.settings.namespace}))
            && !is_set(selector, "matchExpressions")
            && field_is(service, "name", "dark-factory-admission")
            && field_is(service, "namespace", "wol-proxy")
            && field_is(service, "path", path)
            && service.get("port").is_none_or(|port| port == 443)
            && is_set(client, "caBundle")
    }

    /// May the pod with this name and uid be bound to a node now?
    pub async fn can_bind(&self, name: &str, uid: &str) -> Result<bool, String> {
        let pod = self.get(&self.pod_path(name)).await?;
        let (Some(meta), Some(spec)) = (
            optional_object(&pod, "metadata").filter(|meta| field_is(meta, "name", name)),
            optional_object(&pod, "spec"),
        ) else {
            return Err("invalid bound pod".to_string());
        };
        if !field_is(meta, "uid", uid) {
            return Ok(false);
        }
        let gates = optional_list(spec, "schedulingGates").ok_or("invalid pod scheduling gates")?;
        if has_gate(gates) {
            return Ok(false);
        }
        self.check(&pod).await
    }

    /// Does the ungated pod carry the token of the current release, and is
    /// its workspace reserved for it?
    pub async fn can_release(&self, pod: &Value) -> Result<bool, String> {
        let Some(token) = pod
            .get("metadata")
            .and_then(|meta| meta.get("annotations"))
            .and_then(|annotations| annotations.get(RELEASE_TOKEN))
            .and_then(Value::as_str)
        else {
            return Ok(false);
        };
        let state = self.read_state().await?;
        if self.release_token(&state).as_deref() != Some(token) {
            return Ok(false);
        }
        self.check(pod).await
    }

    /// May this claim be deleted? Only when no pod can still use it.
    pub async fn can_delete_workspace(&self, claim: &Value) -> Result<bool, String> {
        let meta = claim.get("metadata").unwrap_or(&NULL);
        let (Some(name), Some(_)) = (non_empty(meta, "name"), non_empty(meta, "uid")) else {
            return Err("workspace claim identity is incomplete".to_string());
        };
        for pod in self.pods("").await? {
            let spec = pod
                .get("spec")
                .filter(|spec| spec.is_object())
                .ok_or("invalid Kubernetes pod")?;
            let volumes = optional_list(spec, "volumes").ok_or("invalid Kubernetes pod volumes")?;
            for volume in volumes {
                // Generic ephemeral claims can be generated from pod and volume names.
                if volume.get("ephemeral").is_some() {
                    return Ok(false);
                }
                if let Some(source) = volume.get("persistentVolumeClaim") {
                    let used = non_empty(source, "claimName")
                        .ok_or("invalid Kubernetes pod claim reference")?;
                    if used == name {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    pub async fn has_gated_pods(&self) -> Result<bool, String> {
        for pod in self.factory_pods().await? {
            let spec = optional_object(&pod, "spec")
                .filter(|_| pod.is_object())
                .ok_or("invalid Kubernetes pod")?;
            if has_gate(
                optional_list(spec, "schedulingGates").ok_or("invalid pod scheduling gates")?,
            ) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Remove only our gate from the current revision of each factory pod.
    /// The gate node must be in phase `releasing` with exactly this identity.
    pub async fn release_gates(
        &self,
        epoch: u64,
        owner: &str,
        anchor: &str,
    ) -> Result<(), ReleaseError> {
        // Up to the first write nothing can be in flight.
        let rejected = |message: &str| ReleaseError::Rejected(message.to_string());
        if epoch < 1 || owner.is_empty() || anchor.is_empty() {
            return Err(rejected("release ownership identity is required"));
        }
        let token = format!("{epoch}:{owner}:{anchor}");
        let deadline = Instant::now() + RELEASE_TIMEOUT;
        let (mut busy, mut pod_rejected) = (false, None);
        for pod in self.factory_pods().await.map_err(ReleaseError::Rejected)? {
            // One closed gate must not starve unrelated tasks.
            match self.release_pod(&pod, &token, deadline).await {
                Err(ReleaseError::Busy) => busy = true,
                Err(ReleaseError::PodRejected(reason)) => {
                    let name = pod["metadata"]["name"].as_str().unwrap_or("unnamed");
                    pod_rejected.get_or_insert_with(|| format!("{name}: {reason}"));
                }
                outcome => outcome?,
            }
        }
        match pod_rejected {
            Some(reason) => Err(ReleaseError::PodRejected(reason)),
            None if busy => Err(ReleaseError::Busy),
            None => Ok(()),
        }
    }

    /// Reserve the workspace of one pod, when it is gated, and remove the gate.
    async fn release_pod(
        &self,
        pod: &Value,
        token: &str,
        deadline: Instant,
    ) -> Result<(), ReleaseError> {
        let rejected = |message: &str| ReleaseError::PodRejected(message.to_string());
        let late = || ReleaseError::Rejected("the release takes too long".to_string());
        let (Some(meta), Some(spec)) = (
            optional_object(pod, "metadata").filter(|_| pod.is_object()),
            optional_object(pod, "spec"),
        ) else {
            return Err(rejected("invalid Kubernetes pod"));
        };
        if is_set(meta, "deletionTimestamp") {
            return Ok(());
        }
        let gates = optional_list(spec, "schedulingGates")
            .ok_or_else(|| rejected("invalid pod scheduling gates"))?;
        let Some(index) = gates.iter().position(|gate| field_is(gate, "name", GATE)) else {
            return Ok(());
        };
        let (Some(name), Some(uid), Some(version)) = (
            non_empty(meta, "name"),
            non_empty(meta, "uid"),
            non_empty(meta, "resourceVersion"),
        ) else {
            return Err(rejected("pod identity is incomplete"));
        };
        let annotate = match meta.get("annotations") {
            None => json!({"op": "add", "path": "/metadata/annotations",
                           "value": {RELEASE_TOKEN: token}}),
            Some(annotations) if annotations.is_object() => json!({
                "op": "add",
                "path": format!("/metadata/annotations/{}", RELEASE_TOKEN.replace('/', "~1")),
                "value": token,
            }),
            Some(_) => return Err(rejected("invalid pod annotations")),
        };
        if Instant::now() >= deadline {
            return Err(late());
        }
        tokio::time::timeout_at(deadline, self.reserve(pod, token))
            .await
            .map_err(|_| late())??;
        let patch = json!([
            {"op": "test", "path": "/metadata/uid", "value": uid},
            {"op": "test", "path": "/metadata/resourceVersion", "value": version},
            {"op": "test", "path": format!("/spec/schedulingGates/{index}/name"), "value": GATE},
            annotate,
            {"op": "remove", "path": format!("/spec/schedulingGates/{index}")},
        ]);
        timed(self.kube.patch(&self.pod_path(name), patch))
            .await
            .map_err(ReleaseError::from_patch)
    }

    async fn read_state(&self) -> Result<ConfigMap, String> {
        let state = timed(self.store.read())
            .await
            .map_err(|err| err.to_string())?;
        // An empty resourceVersion would turn the replace into a blind write.
        let missing = |field: &Option<String>| field.as_deref().unwrap_or_default().is_empty();
        if missing(&state.metadata.uid) || missing(&state.metadata.resource_version) {
            return Err("interlock state is invalid".to_string());
        }
        Ok(state)
    }

    /// The token of the release that is current in `state`; `None` when the
    /// gate node is not releasing.
    fn release_token(&self, state: &ConfigMap) -> Option<String> {
        let (data, uid) = (state.data.as_ref()?, state.metadata.uid.as_ref()?);
        let owner = data.get("owner").filter(|owner| !owner.is_empty())?;
        let node = data.get(&format!("node.{}", self.settings.nodes[0]))?;
        let UniqueMap::<Value>(node) = serde_json::from_str(node).ok()?;
        let epoch = node.get("epoch")?.as_u64()?;
        (node.get("phase")? == "releasing").then(|| format!("{epoch}:{owner}:{uid}"))
    }

    /// The workspace of a sandbox pod; `None` for a pod without a claim.
    async fn identity(&self, pod: &Value) -> Result<Option<Identity>, String> {
        let key = pod
            .get("metadata")
            .and_then(|meta| meta.get("labels"))
            .and_then(|labels| labels.get("dark-factory.io/task-key"))
            .and_then(Value::as_str)
            .filter(|key| valid_task_key(key))
            .ok_or("invalid sandbox task identity")?;
        if ephemeral_workspace(pod, &self.settings, key)? {
            return Ok(None);
        }
        let claim = self
            .get(&format!(
                "{}/task-{}",
                self.namespaced("persistentvolumeclaims"),
                key.to_ascii_lowercase()
            ))
            .await?;
        workspace_identity(pod, &claim, &self.settings).map(Some)
    }

    fn record(&self, identity: &Identity) -> Record {
        BTreeMap::from([
            ("claim_uid".to_string(), json!(identity.claim_uid)),
            ("pod_name".to_string(), json!(identity.pod_name)),
            ("pod_uid".to_string(), json!(identity.pod_uid)),
            ("possible_nodes".to_string(), json!(self.kubernetes_nodes)),
        ])
    }

    /// Is the workspace of this pod reserved for it? Never writes.
    async fn check(&self, pod: &Value) -> Result<bool, String> {
        let Some(identity) = self.identity(pod).await? else {
            return Ok(true);
        };
        let records = parse_records(&self.read_state().await?)?;
        Ok(records.get(&identity.claim_name) == Some(&self.record(&identity)))
    }

    /// Reserve the pod's workspace under the release `token`. The heartbeats
    /// write to the same ConfigMap: a conflict runs every check again.
    async fn reserve(&self, pod: &Value, token: &str) -> Result<(), ReleaseError> {
        let mut delay = CAS_BASE_DELAY;
        for attempt in 0..=CAS_MAX_RETRIES {
            if attempt > 0 {
                tokio::time::sleep(jittered_backoff(delay)).await;
                delay = (delay * 2).min(CAS_MAX_DELAY);
            }
            if self.try_reserve(pod, token).await? {
                return Ok(());
            }
        }
        Err(ReleaseError::Rejected(
            "the workspace reservation kept conflicting".to_string(),
        ))
    }

    /// One attempt; false after a conflict. The write is one compare-and-swap
    /// on the state that proved the release to be current.
    async fn try_reserve(&self, pod: &Value, token: &str) -> Result<bool, ReleaseError> {
        let Some(identity) = self
            .identity(pod)
            .await
            .map_err(ReleaseError::PodRejected)?
        else {
            return Ok(true);
        };
        let mut state = self.read_state().await.map_err(ReleaseError::Rejected)?;
        if self.release_token(&state).as_deref() != Some(token) {
            return Err(ReleaseError::Rejected(
                "workspace reservation requires the current release owner".to_string(),
            ));
        }
        let mut records = parse_records(&state).map_err(ReleaseError::Rejected)?;
        let desired = self.record(&identity);
        if let Some(previous) = records.get(&identity.claim_name) {
            if *previous == desired {
                return Ok(true);
            }
            if previous.get("possible_nodes") != desired.get("possible_nodes") {
                return Err(ReleaseError::PodRejected(
                    "workspace worker pool changed".to_string(),
                ));
            }
            if !self
                .previous_gone(previous)
                .await
                .map_err(ReleaseError::PodRejected)?
            {
                return Err(ReleaseError::Busy);
            }
        }
        records.insert(identity.claim_name, desired);
        // Sorted keys and no spaces: the exact format of the Python proxy.
        state
            .data
            .get_or_insert_default()
            .insert(RECORDS_KEY.to_string(), json!(records).to_string());
        match timed(self.store.write(state)).await {
            Ok(()) => Ok(true),
            Err(ApiError::Status(409, _)) => Ok(false),
            // Even if this write still lands: no gate was opened with it, and
            // leaving `releasing` replaces the same ConfigMap, so afterwards
            // it can only conflict.
            Err(err) => Err(ReleaseError::Rejected(err.to_string())),
        }
    }

    /// Is the pod that holds a reservation deleted or replaced?
    async fn previous_gone(&self, previous: &Record) -> Result<bool, String> {
        let field = |key: &str| previous.get(key).and_then(Value::as_str);
        let (Some(name), Some(uid)) = (field("pod_name"), field("pod_uid")) else {
            return Err("previous pod identity is invalid".to_string());
        };
        let pod = match timed(self.kube.get(&self.pod_path(name))).await {
            Err(ApiError::Status(404, _)) => return Ok(true),
            outcome => outcome.map_err(|err| err.to_string())?,
        };
        let meta = pod.get("metadata").unwrap_or(&NULL);
        match non_empty(meta, "uid") {
            Some(current)
                if field_is(meta, "name", name)
                    && field_is(meta, "namespace", &self.settings.namespace) =>
            {
                Ok(current != uid)
            }
            _ => Err("previous pod response is invalid".to_string()),
        }
    }
}

/// `timed` bounds the single calls.
impl GateRelease for SandboxGate {
    fn verify(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(self.verify_admission())
    }

    fn has_gated(&self) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(self.has_gated_pods())
    }

    fn release<'a>(
        &'a self,
        epoch: u64,
        owner: &'a str,
        anchor: &'a str,
    ) -> BoxFuture<'a, Result<(), ReleaseError>> {
        Box::pin(self.release_gates(epoch, owner, anchor))
    }
}

fn rule_covers(rule: &Value, resource: &str, operations: &[&str]) -> bool {
    let has = |key: &str, item: &str| {
        rule.get(key)
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(|value| value == item))
    };
    has("apiGroups", "")
        && has("apiVersions", "v1")
        && has("resources", resource)
        && operations.iter().all(|item| has("operations", item))
        && rule
            .get("scope")
            .is_none_or(|scope| scope == "Namespaced" || scope == "*")
}

/// The [`KubeApi`] on the real API server.
pub mod kube_api {
    use super::{ApiError, BoxFuture, KubeApi, Value};
    use axum::http::Request;

    pub struct KubeSandboxApi {
        client: kube::Client,
    }

    impl KubeSandboxApi {
        /// The client must not retry on its own (see `kube_client` in main.rs).
        pub fn new(client: kube::Client) -> KubeSandboxApi {
            KubeSandboxApi { client }
        }

        fn send(
            &self,
            request: Result<Request<Vec<u8>>, axum::http::Error>,
        ) -> BoxFuture<'static, Result<Value, ApiError>> {
            let client = self.client.clone();
            Box::pin(async move {
                let request = request.map_err(|err| ApiError::Other(err.to_string()))?;
                client.request(request).await.map_err(|err| match err {
                    kube::Error::Api(status) => ApiError::Status(status.code, status.message),
                    other => ApiError::Other(other.to_string()),
                })
            })
        }
    }

    impl KubeApi for KubeSandboxApi {
        fn get(&self, path: &str) -> BoxFuture<'static, Result<Value, ApiError>> {
            self.send(Request::get(path).body(Vec::new()))
        }

        fn patch(&self, path: &str, patch: Value) -> BoxFuture<'static, Result<(), ApiError>> {
            let call = self.send(
                Request::patch(path)
                    .header("Content-Type", "application/json-patch+json")
                    .body(patch.to_string().into_bytes()),
            );
            Box::pin(async move { call.await.map(|_| ()) })
        }
    }
}

/// Fakes and fixtures, shared with the admission tests.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    pub const PODS: &str = "/api/v1/namespaces/sandboxes/pods";
    pub const FACTORY_PODS: &str =
        "/api/v1/namespaces/sandboxes/pods?labelSelector=dark-factory.io%2Finstance%3Dfactory";
    pub const CLAIM: &str = "/api/v1/namespaces/sandboxes/persistentvolumeclaims/task-df-1";
    pub const DELETE_ACTOR: &str = "system:serviceaccount:factory:control-plane";
    pub const TOKEN: &str = "3:coordinator:anchor";

    /// Scripted answers by path; an unknown path is a 404.
    #[derive(Default)]
    pub struct FakeKube {
        pub answers: Mutex<HashMap<String, Result<Value, ApiError>>>,
        pub gets: Mutex<Vec<String>>,
        pub get_delay: Mutex<Duration>,
        pub patches: Mutex<Vec<(String, Value)>>,
        pub patch_error: Mutex<Option<ApiError>>,
    }

    impl FakeKube {
        pub fn set(&self, path: &str, answer: Value) {
            self.answers
                .lock()
                .unwrap()
                .insert(path.to_string(), Ok(answer));
        }
        pub fn fail(&self, path: &str, error: ApiError) {
            self.answers
                .lock()
                .unwrap()
                .insert(path.to_string(), Err(error));
        }
        pub fn remove(&self, path: &str) {
            self.answers.lock().unwrap().remove(path);
        }
        /// The pod answers its own path and is the only one in every list.
        pub fn set_pod(&self, pod: &Value) {
            let name = pod["metadata"]["name"].as_str().unwrap();
            self.set(&format!("{PODS}/{name}"), pod.clone());
            self.set(PODS, json!({"items": [pod]}));
            self.set(FACTORY_PODS, json!({"items": [pod]}));
        }
    }

    impl KubeApi for FakeKube {
        fn get(&self, path: &str) -> BoxFuture<'static, Result<Value, ApiError>> {
            self.gets.lock().unwrap().push(path.to_string());
            let answer = self.answers.lock().unwrap().get(path).cloned();
            let answer = answer.unwrap_or_else(|| Err(ApiError::Status(404, format!("no {path}"))));
            let delay = *self.get_delay.lock().unwrap();
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                answer
            })
        }
        fn patch(&self, path: &str, patch: Value) -> BoxFuture<'static, Result<(), ApiError>> {
            self.patches.lock().unwrap().push((path.to_string(), patch));
            let error = self.patch_error.lock().unwrap().clone();
            Box::pin(async move { error.map_or(Ok(()), Err) })
        }
    }

    pub struct FakeStore {
        pub data: Mutex<BTreeMap<String, String>>,
        pub uid: Mutex<String>,
        pub revision: Mutex<u64>,
        pub writes: Mutex<usize>,
        /// Somebody else writes just before each of the next N writes.
        pub races: Mutex<usize>,
        /// The replace is applied but its answer is lost.
        pub lose_response: Mutex<bool>,
        pub write_delay: Mutex<Duration>,
        /// The next two readers wait for each other: both see the same revision.
        pub read_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
        this: std::sync::Weak<FakeStore>,
    }

    impl FakeStore {
        fn new() -> Arc<FakeStore> {
            let data = [
                ("epoch", "3"),
                ("owner", "coordinator"),
                ("phase", "idle"),
                ("http_active", "0"),
                ("node.desktop", r#"{"epoch":3,"phase":"releasing"}"#),
                (RECORDS_KEY, "{}"),
            ];
            Arc::new_cyclic(|this| FakeStore {
                data: Mutex::new(data.map(|(k, v)| (k.to_string(), v.to_string())).into()),
                uid: Mutex::new("anchor".to_string()),
                revision: Mutex::new(7),
                writes: Mutex::new(0),
                races: Mutex::new(0),
                lose_response: Mutex::new(false),
                write_delay: Mutex::default(),
                read_barrier: Mutex::new(None),
                this: this.clone(),
            })
        }
        pub fn put(&self, key: &str, value: &str) {
            self.data
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
        }
        pub fn records(&self) -> Value {
            serde_json::from_str(&self.data.lock().unwrap()[RECORDS_KEY]).unwrap()
        }
    }

    impl ReservationStore for FakeStore {
        fn read(&self) -> BoxFuture<'static, Result<ConfigMap, ApiError>> {
            let mut state = ConfigMap {
                data: Some(self.data.lock().unwrap().clone()),
                ..Default::default()
            };
            state.metadata.uid = Some(self.uid.lock().unwrap().clone());
            state.metadata.resource_version = Some(self.revision.lock().unwrap().to_string());
            let barrier = self.read_barrier.lock().unwrap().clone();
            let store = self.this.upgrade().unwrap();
            Box::pin(async move {
                if let Some(barrier) = barrier {
                    barrier.wait().await;
                    *store.read_barrier.lock().unwrap() = None;
                }
                Ok(state)
            })
        }
        fn write(&self, configmap: ConfigMap) -> BoxFuture<'static, Result<(), ApiError>> {
            let store = self.this.upgrade().unwrap();
            let delay = *self.write_delay.lock().unwrap();
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                let mut revision = store.revision.lock().unwrap();
                let mut races = store.races.lock().unwrap();
                if *races > 0 {
                    *races -= 1;
                    *revision += 1;
                }
                if configmap.metadata.resource_version != Some(revision.to_string()) {
                    return Err(ApiError::Status(409, "conflict".to_string()));
                }
                *revision += 1;
                *store.writes.lock().unwrap() += 1;
                *store.data.lock().unwrap() = configmap.data.unwrap();
                if *store.lose_response.lock().unwrap() {
                    return Err(ApiError::Other("response lost".to_string()));
                }
                Ok(())
            })
        }
    }

    pub struct Harness {
        pub kube: Arc<FakeKube>,
        pub store: Arc<FakeStore>,
        pub gate: Arc<SandboxGate>,
    }

    pub fn settings() -> AdmissionSettings {
        let file = |name: &str| format!("{}/testdata/{name}", env!("CARGO_MANIFEST_DIR"));
        AdmissionSettings {
            listen: "127.0.0.1:0".to_string(),
            namespace: "sandboxes".to_string(),
            instance: "factory".to_string(),
            storage_class: "dark-factory-nfs".to_string(),
            delete_actor: DELETE_ACTOR.to_string(),
            nodes: vec!["desktop".to_string(), "gpu".to_string()],
            cert_path: file("test-only-a.crt"),
            key_path: file("test-only-a.key"),
        }
    }

    /// Kubernetes calls the nodes differently than the configuration.
    pub fn kubernetes_nodes(settings: &AdmissionSettings) -> Vec<String> {
        let name = |node: &String| format!("k8s-{node}");
        settings.nodes.iter().map(name).collect()
    }

    pub fn harness_with(settings: AdmissionSettings) -> Harness {
        let (kube, store) = (Arc::new(FakeKube::default()), FakeStore::new());
        let kubernetes = kubernetes_nodes(&settings);
        let gate = SandboxGate::new(kube.clone(), store.clone(), settings, kubernetes).unwrap();
        Harness {
            kube,
            store,
            gate: Arc::new(gate),
        }
    }

    /// The gated fixture pod and its claim exist and the release is current.
    pub fn harness() -> Harness {
        let harness = harness_with(settings());
        let (pod, claim) = fixtures();
        harness.kube.set_pod(&pod);
        harness.kube.set(CLAIM, claim);
        harness
    }

    /// The paths and the contents of both webhook configurations.
    pub fn admission_configuration() -> ([String; 2], [Value; 2]) {
        const BASE: &str = "/apis/admissionregistration.k8s.io/v1";
        let paths = ["mutating", "validating"]
            .map(|kind| format!("{BASE}/{kind}webhookconfigurations/dark-factory-sandbox-gate"));
        let rule = |resources: Value, operations: Value| {
            json!({"apiGroups": [""], "apiVersions": ["v1"], "resources": resources,
                   "operations": operations, "scope": "Namespaced"})
        };
        let hook = |path: &str, rules: Value| {
            json!({"webhooks": [{
                "failurePolicy": "Fail",
                "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "sandboxes"}},
                "clientConfig": {"caBundle": "Y2E=", "service": {
                    "name": "dark-factory-admission", "namespace": "wol-proxy", "path": path,
                    "port": 443,
                }},
                "rules": rules,
            }]})
        };
        let good = [
            hook(
                "/mutate",
                json!([
                    rule(json!(["pods"]), json!(["CREATE"])),
                    rule(
                        json!(["persistentvolumeclaims"]),
                        json!(["CREATE", "UPDATE"])
                    ),
                ]),
            ),
            hook(
                "/validate",
                json!([
                    rule(json!(["pods"]), json!(["CREATE", "UPDATE"])),
                    rule(json!(["pods/binding", "bindings"]), json!(["CREATE"])),
                    rule(
                        json!(["persistentvolumeclaims"]),
                        json!(["CREATE", "UPDATE", "DELETE"])
                    ),
                ]),
            ),
        ];
        (paths, good)
    }

    pub fn set_admission(kube: &FakeKube) {
        let (paths, configurations) = admission_configuration();
        for (path, configuration) in paths.iter().zip(configurations) {
            kube.set(path, configuration);
        }
    }

    pub fn fixtures() -> (Value, Value) {
        let labels = json!({"app.kubernetes.io/managed-by": "dark-factory",
                            "dark-factory.io/instance": "factory",
                            "dark-factory.io/task-key": "DF-1"});
        let pod = json!({
            "metadata": {"namespace": "sandboxes", "name": "run-df-1-1", "uid": "pod-uid",
                         "resourceVersion": "7", "labels": labels},
            "spec": {
                "securityContext": {"runAsNonRoot": true, "runAsUser": 1000, "runAsGroup": 1000,
                                    "fsGroup": 1000, "fsGroupChangePolicy": "OnRootMismatch"},
                "volumes": [{"name": "task-data",
                             "persistentVolumeClaim": {"claimName": "task-df-1"}}],
                "schedulingGates": [{"name": GATE}],
            },
        });
        let claim = json!({
            "metadata": {"namespace": "sandboxes", "name": "task-df-1", "uid": "claim-uid",
                         "labels": labels},
            "spec": {"storageClassName": "dark-factory-nfs", "accessModes": ["ReadWriteOncePod"]},
        });
        (pod, claim)
    }

    /// The fixture pod after the release patch.
    pub fn released(pod: &Value) -> Value {
        let mut pod = pod.clone();
        pod["spec"]["schedulingGates"] = json!([]);
        pod["metadata"]["annotations"] = json!({RELEASE_TOKEN: TOKEN});
        pod
    }

    /// Remove the key at a JSON pointer.
    pub fn remove(value: &mut Value, parent: &str, key: &str) {
        let parent = value.pointer_mut(parent).unwrap().as_object_mut().unwrap();
        assert!(parent.remove(key).is_some());
    }

    pub fn push(value: &mut Value, list: &str, item: Value) {
        value
            .pointer_mut(list)
            .unwrap()
            .as_array_mut()
            .unwrap()
            .push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    async fn release(harness: &Harness) -> Result<(), ReleaseError> {
        harness.gate.release_gates(3, "coordinator", "anchor").await
    }

    fn rejected(outcome: Result<(), ReleaseError>) -> bool {
        matches!(
            outcome,
            Err(ReleaseError::Rejected(_) | ReleaseError::PodRejected(_))
        )
    }

    fn patches(harness: &Harness) -> usize {
        harness.kube.patches.lock().unwrap().len()
    }

    /// The next run of the same task: a new pod, the old one stays readable.
    fn second_run() -> Value {
        let (mut pod, _) = fixtures();
        pod["metadata"]["name"] = json!("run-df-1-2");
        pod["metadata"]["uid"] = json!("pod-2");
        pod["metadata"]["resourceVersion"] = json!("8");
        pod
    }

    // --- identity ---

    #[test]
    fn the_identity_is_pinned_to_pod_and_claim() {
        let (mut pod, claim) = fixtures();
        for volume in [
            json!({"name": "factory-runtime", "image": {"reference": "example.invalid/runtime"}}),
            json!({"name": "tls", "csi": {"driver": "csi.cert-manager.io", "readOnly": true}}),
            json!({"name": "tmpfs", "emptyDir": {"medium": "Memory"}}),
        ] {
            push(&mut pod, "/spec/volumes", volume);
        }
        assert_eq!(
            workspace_identity(&pod, &claim, &settings()).unwrap(),
            Identity {
                claim_name: "task-df-1".to_string(),
                claim_uid: "claim-uid".to_string(),
                pod_name: "run-df-1-1".to_string(),
                pod_uid: "pod-uid".to_string(),
            }
        );
    }

    #[test]
    fn invalid_or_ambiguous_identities_are_rejected() {
        type Change = fn(&mut Value, &mut Value);
        let changes: &[Change] = &[
            |p, _| p["metadata"]["uid"] = json!(""),
            |_, c| c["metadata"]["uid"] = json!(""),
            |p, _| p["metadata"]["namespace"] = json!("other"),
            |_, c| c["metadata"]["namespace"] = json!("other"),
            |p, _| p["metadata"]["deletionTimestamp"] = json!("now"),
            |_, c| c["metadata"]["deletionTimestamp"] = json!("now"),
            |p, _| p["metadata"]["labels"]["dark-factory.io/instance"] = json!("other"),
            |p, _| p["metadata"]["labels"]["dark-factory.io/task-key"] = json!("DF-2"),
            |p, _| p["metadata"]["labels"]["app.kubernetes.io/managed-by"] = json!("other"),
            |_, c| c["metadata"]["labels"]["dark-factory.io/task-key"] = json!("DF-2"),
            |_, c| c["metadata"]["name"] = json!("task-df-2"),
            |_, c| c["spec"]["storageClassName"] = json!("other-storage"),
            |_, c| c["spec"]["accessModes"] = json!(["ReadWriteOnce"]),
            |p, _| p["spec"]["volumes"] = json!([]),
            |p, _| p["spec"]["volumes"] = json!("bad"),
            |p, _| {
                push(
                    p,
                    "/spec/volumes",
                    json!({"name": "other",
                    "persistentVolumeClaim": {"claimName": "task-df-1"}}),
                )
            },
            |p, _| {
                p["spec"]["volumes"][0]["persistentVolumeClaim"]["claimName"] = json!("task-df-2")
            },
            |p, _| {
                push(
                    p,
                    "/spec/volumes",
                    json!({"name": "x", "nfs": {"server": "nas"}}),
                )
            },
            |p, _| {
                push(
                    p,
                    "/spec/volumes",
                    json!({"name": "x", "hostPath": {"path": "/"}}),
                )
            },
            |p, _| {
                push(
                    p,
                    "/spec/volumes",
                    json!({"name": "x", "csi": {"driver": "nfs.csi.k8s.io"}}),
                )
            },
            |p, _| {
                push(
                    p,
                    "/spec/volumes",
                    json!({"name": "x", "csi": {"driver": "csi.cert-manager.io"}}),
                )
            },
            |p, _| push(p, "/spec/volumes", json!({"name": "x", "ephemeral": {}})),
            |p, _| {
                push(
                    p,
                    "/spec/volumes",
                    json!({"name": "x", "image": {}, "nfs": {}}),
                )
            },
            |p, _| push(p, "/spec/volumes", json!({"name": "x"})),
            |p, _| remove(p, "/spec/securityContext", "fsGroupChangePolicy"),
            |p, _| p["spec"]["securityContext"]["fsGroupChangePolicy"] = json!("Always"),
            |p, _| p["spec"]["securityContext"]["fsGroup"] = json!(42),
            |p, _| p["spec"]["securityContext"]["runAsUser"] = json!(0),
            |p, _| p["spec"]["securityContext"]["runAsGroup"] = json!(0),
            |p, _| p["spec"]["securityContext"]["runAsNonRoot"] = json!(false),
            |p, _| remove(p, "/spec", "securityContext"),
            |p, _| p["spec"]["containers"] = json!([{"securityContext": {"runAsUser": 0}}]),
        ];
        for (index, change) in changes.iter().enumerate() {
            let (mut pod, mut claim) = fixtures();
            change(&mut pod, &mut claim);
            assert!(
                workspace_identity(&pod, &claim, &settings()).is_err(),
                "case {index}"
            );
        }
    }

    #[test]
    fn task_keys_follow_the_dark_factory_pattern() {
        for key in [
            "DF-1",
            "DF-1-CHAT",
            "A1-99",
            "ABCDEFGHIJ-12345678901234567890",
        ] {
            assert!(valid_task_key(key), "{key}");
        }
        for key in [
            "../../invalid",
            "DF-1-chat",
            "DF-1-CHAT-CHAT",
            "DF-CHAT",
            "DF-0-CHAT",
            "",
            "DF",
            "D-1",
            "1F-1",
            "df-1",
            "DF-01",
            "DF-",
            "DF-1 ",
            "DF-1\n",
            "ABCDEFGHIJK-1",
            "DF-123456789012345678901",
        ] {
            assert!(!valid_task_key(key), "{key}");
        }
    }

    // --- the read-only check ---

    #[tokio::test]
    async fn a_matching_reservation_passes_and_nothing_else_does() {
        let harness = harness();
        let (pod, mut claim) = fixtures();
        let record = json!({"claim_uid": "claim-uid", "pod_name": "run-df-1-1",
                            "pod_uid": "pod-uid", "possible_nodes": ["k8s-desktop", "k8s-gpu"]});
        harness
            .store
            .put(RECORDS_KEY, &json!({"task-df-1": record}).to_string());
        assert_eq!(harness.gate.check(&pod).await, Ok(true));
        for (key, value) in [
            ("claim_uid", json!("other")),
            ("pod_name", json!("other")),
            ("pod_uid", json!("other")),
            ("possible_nodes", json!(["k8s-desktop"])),
            ("possible_nodes", json!(["k8s-gpu", "k8s-desktop"])),
            ("possible_nodes", json!(["desktop", "gpu"])),
        ] {
            let mut other = record.clone();
            other[key] = value;
            harness
                .store
                .put(RECORDS_KEY, &json!({"task-df-1": other}).to_string());
            assert_eq!(harness.gate.check(&pod).await, Ok(false), "{key}");
        }
        harness
            .store
            .put(RECORDS_KEY, &json!({"task-df-2": record}).to_string());
        assert_eq!(harness.gate.check(&pod).await, Ok(false));
        harness
            .store
            .put(RECORDS_KEY, &json!({"task-df-1": record}).to_string());
        claim["metadata"]["uid"] = json!("replacement");
        harness.kube.set(CLAIM, claim);
        assert_eq!(harness.gate.check(&pod).await, Ok(false));
        assert_eq!(*harness.store.writes.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn an_invalid_task_key_never_reaches_the_api() {
        let harness = harness();
        let (mut pod, _) = fixtures();
        for key in [
            json!("../../invalid"),
            json!("DF-0-CHAT"),
            json!(1),
            json!(null),
        ] {
            pod["metadata"]["labels"]["dark-factory.io/task-key"] = key;
            assert!(harness.gate.check(&pod).await.is_err());
        }
        assert!(harness.kube.gets.lock().unwrap().is_empty());
    }

    fn ephemeral_chat() -> Value {
        let (mut pod, _) = fixtures();
        pod["metadata"]["labels"]["dark-factory.io/task-key"] = json!("DF-1-CHAT");
        pod["spec"]["volumes"] = json!([
            {"name": "task-data", "emptyDir": {"sizeLimit": "10Gi"}},
            {"name": "tmpfs", "emptyDir": {"medium": "Memory"}},
            {"name": "tls", "csi": {"driver": "csi.cert-manager.io", "readOnly": true}},
        ]);
        pod
    }

    #[tokio::test]
    async fn an_ephemeral_chat_is_validated_but_has_nothing_to_reserve() {
        let harness = harness();
        let pod = ephemeral_chat();
        assert_eq!(harness.gate.check(&pod).await, Ok(true));
        assert_eq!(harness.gate.reserve(&pod, TOKEN).await, Ok(()));
        let changes: &[fn(&mut Value)] = &[
            |p| drop(p["spec"]["volumes"].as_array_mut().unwrap().remove(0)),
            |p| p["spec"]["volumes"][0] = json!({"name": "task-data", "hostPath": {"path": "/"}}),
            |p| p["spec"]["volumes"][0] = json!({"name": "task-data", "image": {}}),
            |p| {
                push(
                    p,
                    "/spec/volumes",
                    json!({"name": "task-data", "emptyDir": {}}),
                )
            },
            |p| {
                push(
                    p,
                    "/spec/volumes",
                    json!({"name": "bypass", "nfs": {"server": "nas"}}),
                )
            },
            |p| p["spec"]["securityContext"]["runAsUser"] = json!(0),
            |p| p["metadata"]["labels"]["dark-factory.io/instance"] = json!("other"),
            |p| p["metadata"]["namespace"] = json!("other"),
            |p| p["metadata"]["deletionTimestamp"] = json!("now"),
        ];
        for (index, change) in changes.iter().enumerate() {
            let mut pod = ephemeral_chat();
            change(&mut pod);
            assert!(harness.gate.check(&pod).await.is_err(), "case {index}");
            assert!(
                rejected(harness.gate.reserve(&pod, TOKEN).await),
                "case {index}"
            );
        }
        assert!(harness.kube.gets.lock().unwrap().is_empty());
        assert_eq!(*harness.store.writes.lock().unwrap(), 0);
    }

    // --- reservations ---

    #[tokio::test]
    async fn the_reservation_is_written_in_the_python_format() {
        let harness = harness();
        harness.store.put(
            RECORDS_KEY,
            r#"{"task-zz-9": {"pod_uid": "u", "pod_name": "p", "claim_uid": "c", "possible_nodes": ["desktop"]}}"#,
        );
        release(&harness).await.unwrap();
        let data = harness.store.data.lock().unwrap();
        assert_eq!(
            data[RECORDS_KEY],
            concat!(
                r#"{"task-df-1":{"claim_uid":"claim-uid","pod_name":"run-df-1-1","#,
                r#""pod_uid":"pod-uid","possible_nodes":["k8s-desktop","k8s-gpu"]},"#,
                r#""task-zz-9":{"claim_uid":"c","pod_name":"p","pod_uid":"u","#,
                r#""possible_nodes":["desktop"]}}"#
            )
        );
        // Every other key is preserved.
        assert_eq!(data["http_active"], "0");
        assert_eq!(data["node.desktop"], r#"{"epoch":3,"phase":"releasing"}"#);
    }

    #[tokio::test]
    async fn only_the_current_release_may_reserve() {
        let node = |value: &str| ("node.desktop", value.to_string());
        for (key, value) in [
            ("owner", "other".to_string()),
            ("owner", String::new()),
            node(r#"{"epoch":3,"phase":"idle"}"#),
            node(r#"{"epoch":3,"phase":"suspending"}"#),
            node(r#"{"epoch":4,"phase":"releasing"}"#),
            node(r#"{"epoch":"3","phase":"releasing"}"#),
            node(r#"{"epoch":4,"epoch":3,"phase":"releasing"}"#),
            node("[3,\"releasing\"]"),
            node("not-json"),
        ] {
            let harness = harness();
            harness.store.put(key, &value);
            assert!(rejected(release(&harness).await), "{key}={value}");
            assert_eq!(harness.store.records(), json!({}));
            assert_eq!(patches(&harness), 0);
            assert_eq!(
                harness.gate.can_release(&released(&fixtures().0)).await,
                Ok(false)
            );
        }
        // The phase of another worker does not count.
        let harness = harness();
        let node = harness.store.data.lock().unwrap().remove("node.desktop");
        harness.store.put("node.gpu", &node.unwrap());
        assert!(rejected(release(&harness).await));
        // A recreated ConfigMap.
        let harness = self::harness();
        *harness.store.uid.lock().unwrap() = "replacement-uid".to_string();
        assert!(rejected(release(&harness).await));
        assert_eq!(patches(&harness), 0);
    }

    #[tokio::test]
    async fn an_incomplete_release_identity_is_rejected() {
        let harness = harness();
        for (epoch, owner, anchor) in [
            (0, "coordinator", "anchor"),
            (3, "", "anchor"),
            (3, "coordinator", ""),
        ] {
            assert!(rejected(
                harness.gate.release_gates(epoch, owner, anchor).await
            ));
        }
        *harness.store.uid.lock().unwrap() = String::new();
        assert!(rejected(release(&harness).await));
        assert!(harness
            .gate
            .can_release(&released(&fixtures().0))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn missing_or_corrupt_records_fail_closed() {
        let valid = r#"{"claim_uid":"c","pod_name":"p","pod_uid":"u","possible_nodes":["n"]}"#;
        for raw in [
            "not-json".to_string(),
            "[]".to_string(),
            r#"{"task-other": null}"#.to_string(),
            r#"{"task-other":{"claim_uid":"claim"}}"#.to_string(),
            format!(r#"{{"task-other":{valid},"task-other":{valid}}}"#),
            format!(r#"{{"":{valid}}}"#),
            format!(r#"{{"t":{}}}"#, valid.replace(r#"["n"]"#, "[]")),
            format!(r#"{{"t":{}}}"#, valid.replace(r#"["n"]"#, r#"["n","n"]"#)),
            format!(r#"{{"t":{}}}"#, valid.replace(r#"["n"]"#, r#"["n",1]"#)),
            format!(r#"{{"t":{}}}"#, valid.replace(r#""p""#, r#""""#)),
            format!(
                r#"{{"t":{}}}"#,
                valid.replace(r#""pod_uid":"u""#, r#""pod_uid":"u","x":1"#)
            ),
            format!(
                r#"{{"t":{}}}"#,
                valid.replace(r#""pod_uid":"u""#, r#""pod_uid":"u","pod_uid":"v""#)
            ),
        ] {
            let harness = harness();
            harness.store.put(RECORDS_KEY, &raw);
            assert!(rejected(release(&harness).await), "{raw}");
            assert!(harness.gate.check(&fixtures().0).await.is_err(), "{raw}");
            assert_eq!(patches(&harness), 0);
            assert_eq!(*harness.store.writes.lock().unwrap(), 0);
        }
        let harness = harness();
        harness.store.data.lock().unwrap().remove(RECORDS_KEY);
        assert!(rejected(release(&harness).await));
        assert_eq!(patches(&harness), 0);
    }

    #[tokio::test]
    async fn competing_pods_cannot_reserve_the_same_workspace() {
        let harness = harness();
        *harness.store.read_barrier.lock().unwrap() = Some(Arc::new(tokio::sync::Barrier::new(2)));
        let (first, second) = (fixtures().0, second_run());
        harness
            .kube
            .set(&format!("{PODS}/run-df-1-2"), second.clone());
        let outcomes = tokio::join!(
            harness.gate.reserve(&first, TOKEN),
            harness.gate.reserve(&second, TOKEN)
        );
        let winner = match outcomes {
            // The loser checks again and finds the winner alive.
            (Ok(()), Err(ReleaseError::Busy)) => "pod-uid",
            (Err(ReleaseError::Busy), Ok(())) => "pod-2",
            other => panic!("not exactly one winner: {other:?}"),
        };
        assert_eq!(harness.store.records()["task-df-1"]["pod_uid"], winner);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reservation_survives_a_few_concurrent_writes() {
        let harness = harness();
        *harness.store.races.lock().unwrap() = 2;
        release(&harness).await.unwrap();
        assert_eq!(harness.store.records()["task-df-1"]["pod_uid"], "pod-uid");
        assert_eq!(patches(&harness), 1);
        let claim_reads = harness.kube.gets.lock().unwrap().clone();
        assert_eq!(claim_reads.iter().filter(|path| *path == CLAIM).count(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn every_reservation_attempt_checks_the_release_again() {
        use crate::interlock::tests::FakeConfigMapApi;
        for (key, value, reserved) in [
            ("activity.pod-b", "{}", true),
            ("owner", "other", false),
            ("node.desktop", r#"{"epoch":4,"phase":"releasing"}"#, false),
            ("node.desktop", r#"{"epoch":3,"phase":"idle"}"#, false),
        ] {
            let fakes = harness();
            let api = Arc::new(FakeConfigMapApi::default());
            api.seed(fakes.store.data.lock().unwrap().clone());
            let gate = SandboxGate::new(
                fakes.kube,
                api.clone(),
                settings(),
                kubernetes_nodes(&settings()),
            )
            .unwrap();
            let anchor = ConfigMapApi::get(&*api)
                .await
                .unwrap()
                .unwrap()
                .metadata
                .uid
                .unwrap();
            // It lands between the read and the write of the first attempt.
            api.interleave(move |data| {
                data.insert(key.to_string(), value.to_string());
            });
            let token = format!("3:coordinator:{anchor}");
            let outcome = gate.reserve(&fixtures().0, &token).await;
            assert_eq!(outcome.is_ok(), reserved, "{key}={value}: {outcome:?}");
            assert_eq!(rejected(outcome), !reserved);
            assert_eq!(api.data()[RECORDS_KEY] != "{}", reserved);
            assert_eq!(api.data()[key], value);
        }
    }

    #[tokio::test]
    async fn the_interlock_store_keeps_the_http_status() {
        use crate::interlock::tests::FakeConfigMapApi;
        let api = FakeConfigMapApi::default();
        assert!(matches!(api.read().await, Err(ApiError::Status(404, _))));
        api.seed(BTreeMap::new());
        let stale = api.read().await.unwrap();
        api.edit(|_| {});
        assert!(matches!(
            api.write(stale).await,
            Err(ApiError::Status(409, _))
        ));
        assert!(matches!(
            ApiError::from(ConfigMapApiError::Status(403, String::new())),
            ApiError::Status(403, _)
        ));
        api.fail_gets(1);
        assert!(matches!(api.read().await, Err(ApiError::Other(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn an_endless_conflict_prevents_reservation_and_release() {
        let harness = harness();
        *harness.store.races.lock().unwrap() = usize::MAX;
        assert!(rejected(release(&harness).await));
        assert_eq!(harness.store.records(), json!({}));
        assert_eq!(patches(&harness), 0);
        // The same holds for a handoff, after the previous pod was checked.
        *harness.store.races.lock().unwrap() = 0;
        release(&harness).await.unwrap();
        harness.kube.remove(&format!("{PODS}/run-df-1-1"));
        harness.kube.set_pod(&second_run());
        *harness.store.races.lock().unwrap() = usize::MAX;
        assert!(rejected(release(&harness).await));
        assert_eq!(harness.store.records()["task-df-1"]["pod_uid"], "pod-uid");
    }

    #[tokio::test]
    async fn a_lost_reservation_answer_is_rejected_and_retries_idempotently() {
        let harness = harness();
        *harness.store.lose_response.lock().unwrap() = true;
        assert!(rejected(release(&harness).await));
        assert_eq!(patches(&harness), 0);
        *harness.store.lose_response.lock().unwrap() = false;
        release(&harness).await.unwrap();
        assert_eq!(*harness.store.writes.lock().unwrap(), 1);
        assert_eq!(patches(&harness), 1);
    }

    #[tokio::test]
    async fn a_late_reservation_cannot_land_after_the_release_ended() {
        use crate::interlock::{tests::FakeConfigMapApi, Interlock, InterlockSettings, NodePhase};
        let api = Arc::new(FakeConfigMapApi::default());
        let settings = InterlockSettings {
            heartbeat_interval: Duration::from_secs(10),
            entry_ttl: Duration::from_secs(45),
        };
        let interlock = Interlock::new(api.clone(), "pod-a".into(), settings, Arc::default());
        interlock.claim(&["desktop".to_string()]).await.unwrap();
        interlock
            .transition("desktop", NodePhase::Idle, NodePhase::Releasing)
            .await
            .unwrap();
        let in_flight = api.read().await.unwrap();
        interlock
            .transition("desktop", NodePhase::Releasing, NodePhase::Idle)
            .await
            .unwrap();
        assert!(matches!(
            api.write(in_flight).await,
            Err(ApiError::Status(409, _))
        ));
    }

    #[tokio::test]
    async fn a_changed_worker_pool_blocks_the_handoff() {
        let harness = harness();
        release(&harness).await.unwrap();
        harness.kube.remove(&format!("{PODS}/run-df-1-1"));
        let mut records = harness.store.records();
        records["task-df-1"]["possible_nodes"] = json!(["desktop"]);
        harness.store.put(RECORDS_KEY, &records.to_string());
        harness.kube.set_pod(&second_run());
        assert_eq!(
            release(&harness).await,
            Err(ReleaseError::PodRejected(
                "run-df-1-2: workspace worker pool changed".to_string()
            ))
        );
    }

    #[tokio::test]
    async fn a_handoff_waits_until_the_previous_pod_is_gone() {
        for new_claim in [false, true] {
            let harness = harness();
            release(&harness).await.unwrap();
            let second = second_run();
            harness.kube.set_pod(&second);
            if new_claim {
                let (_, mut claim) = fixtures();
                claim["metadata"]["uid"] = json!("new-claim-uid");
                harness.kube.set(CLAIM, claim);
            }
            assert_eq!(release(&harness).await, Err(ReleaseError::Busy));
            assert_eq!(patches(&harness), 1);
            assert_eq!(harness.gate.check(&second).await, Ok(false));
            harness.kube.remove(&format!("{PODS}/run-df-1-1"));
            release(&harness).await.unwrap();
            assert_eq!(harness.gate.check(&second).await, Ok(true));
            assert_eq!(harness.gate.check(&fixtures().0).await, Ok(false));
        }
    }

    #[tokio::test]
    async fn an_unknown_previous_pod_does_not_authorize_a_handoff() {
        let harness = harness();
        release(&harness).await.unwrap();
        harness.kube.set_pod(&second_run());
        let old = format!("{PODS}/run-df-1-1");
        for code in [403, 500] {
            harness
                .kube
                .fail(&old, ApiError::Status(code, String::new()));
            assert!(rejected(release(&harness).await));
        }
        for answer in [
            json!({}),
            json!({"metadata": {"name": "run-df-1-1", "namespace": "sandboxes"}}),
            json!({"metadata": {"name": "other", "namespace": "sandboxes", "uid": "new"}}),
            json!({"metadata": {"name": "run-df-1-1", "namespace": "other", "uid": "new"}}),
        ] {
            harness.kube.set(&old, answer);
            assert!(rejected(release(&harness).await));
        }
        assert_eq!(harness.store.records()["task-df-1"]["pod_uid"], "pod-uid");
        assert_eq!(patches(&harness), 1);
        // The same name with a new uid: the old pod is gone.
        harness.kube.set(
            &old,
            json!({"metadata": {"name": "run-df-1-1", "namespace": "sandboxes", "uid": "new"}}),
        );
        release(&harness).await.unwrap();
        assert_eq!(harness.store.records()["task-df-1"]["pod_uid"], "pod-2");
    }

    // --- the gate release ---

    #[tokio::test]
    async fn the_patch_removes_only_our_gate_and_tests_the_revision() {
        let harness = harness();
        let (mut pod, _) = fixtures();
        pod["spec"]["schedulingGates"] = json!([{"name": "other.example/gate"}, {"name": GATE}]);
        harness.kube.set_pod(&pod);
        release(&harness).await.unwrap();
        pod["metadata"]["annotations"] = json!({"a": "b"});
        harness.kube.set_pod(&pod);
        release(&harness).await.unwrap();
        let patch = |annotate: Value| {
            json!([
                {"op": "test", "path": "/metadata/uid", "value": "pod-uid"},
                {"op": "test", "path": "/metadata/resourceVersion", "value": "7"},
                {"op": "test", "path": "/spec/schedulingGates/1/name", "value": GATE},
                annotate,
                {"op": "remove", "path": "/spec/schedulingGates/1"},
            ])
        };
        let path = format!("{PODS}/run-df-1-1");
        assert_eq!(
            *harness.kube.patches.lock().unwrap(),
            [
                (
                    path.clone(),
                    patch(json!({"op": "add", "path": "/metadata/annotations",
                                 "value": {RELEASE_TOKEN: TOKEN}}))
                ),
                (
                    path,
                    patch(json!({"op": "add", "value": TOKEN,
                        "path": "/metadata/annotations/dark-factory.home.timosur.com~1release-token"}))
                ),
            ]
        );
    }

    /// A gated pod of another task, whose claim exists.
    fn other_task(harness: &Harness) -> Value {
        let mut other = second_run();
        other["metadata"]["name"] = json!("run-df-2-1");
        other["metadata"]["labels"]["dark-factory.io/task-key"] = json!("DF-2");
        other["spec"]["volumes"][0]["persistentVolumeClaim"]["claimName"] = json!("task-df-2");
        let (_, mut claim) = fixtures();
        claim["metadata"]["name"] = json!("task-df-2");
        claim["metadata"]["labels"]["dark-factory.io/task-key"] = json!("DF-2");
        harness.kube.set(&CLAIM.replace("df-1", "df-2"), claim);
        other
    }

    #[tokio::test]
    async fn an_unusable_pod_does_not_block_other_tasks() {
        let changes: &[fn(&Harness, &mut Value)] = &[
            |_, p| p["metadata"]["labels"]["dark-factory.io/task-key"] = json!("TOOLONGPROJECT-1"),
            |h, _| h.kube.remove(CLAIM),
            |h, _| h.kube.fail(CLAIM, ApiError::Other("down".to_string())),
            |_, p| p["metadata"]["resourceVersion"] = json!(""),
            |_, p| p["spec"]["schedulingGates"] = json!("bad"),
            |h, _| {
                let record = json!({"claim_uid": "claim-uid", "pod_name": "old", "pod_uid": "old",
                                    "possible_nodes": ["k8s-desktop"]});
                let records = json!({"task-df-1": record});
                h.store.put(RECORDS_KEY, &records.to_string());
            },
        ];
        for (index, change) in changes.iter().enumerate() {
            let harness = harness();
            let (mut bad, _) = fixtures();
            change(&harness, &mut bad);
            let other = other_task(&harness);
            let list = json!({"items": [bad, other]});
            harness.kube.set(FACTORY_PODS, list);
            let outcome = release(&harness).await;
            let Err(ReleaseError::PodRejected(reason)) = outcome else {
                panic!("case {index}: {outcome:?}");
            };
            assert!(reason.starts_with("run-df-1-1: "), "{reason}");
            let patches = harness.kube.patches.lock().unwrap();
            assert_eq!(patches.len(), 1, "case {index}");
            assert_eq!(patches[0].0, format!("{PODS}/run-df-2-1"));
        }
    }

    #[tokio::test]
    async fn a_refused_patch_continues_and_an_unknown_one_stops() {
        for (error, attempts) in [
            (ApiError::Status(409, String::new()), 2),
            (ApiError::Other("response lost".to_string()), 1),
        ] {
            let harness = harness();
            let list = json!({"items": [fixtures().0, other_task(&harness)]});
            harness.kube.set(FACTORY_PODS, list);
            *harness.kube.patch_error.lock().unwrap() = Some(error);
            assert!(release(&harness).await.is_err());
            assert_eq!(patches(&harness), attempts);
        }
    }

    #[tokio::test]
    async fn a_lost_ownership_stops_the_whole_release() {
        let harness = harness();
        let list = json!({"items": [fixtures().0, other_task(&harness)]});
        harness.kube.set(FACTORY_PODS, list);
        harness.store.put("owner", "other");
        assert!(matches!(
            release(&harness).await,
            Err(ReleaseError::Rejected(_))
        ));
        assert_eq!(harness.kube.gets.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_busy_workspace_does_not_block_other_tasks() {
        let harness = harness();
        release(&harness).await.unwrap();
        let list = json!({"items": [second_run(), other_task(&harness)]});
        harness.kube.set(FACTORY_PODS, list);
        assert_eq!(release(&harness).await, Err(ReleaseError::Busy));
        let patches = harness.kube.patches.lock().unwrap();
        assert_eq!(patches.len(), 2);
        assert_eq!(patches[1].0, format!("{PODS}/run-df-2-1"));
        // Independent tasks keep independent reservations.
        assert_eq!(harness.store.records()["task-df-1"]["pod_uid"], "pod-uid");
        assert_eq!(harness.store.records()["task-df-2"]["pod_uid"], "pod-2");
    }

    #[tokio::test]
    async fn only_a_definite_patch_rejection_is_not_uncertain() {
        for (error, definite) in [
            (ApiError::Status(409, String::new()), true),
            (ApiError::Status(422, String::new()), true),
            (ApiError::Status(403, String::new()), true),
            (ApiError::Status(408, String::new()), false),
            (ApiError::Status(429, String::new()), false),
            (ApiError::Status(500, String::new()), false),
            (ApiError::Status(504, String::new()), false),
            (ApiError::Other("response lost".to_string()), false),
        ] {
            let harness = harness();
            *harness.kube.patch_error.lock().unwrap() = Some(error.clone());
            let outcome = release(&harness).await;
            assert_eq!(rejected(outcome.clone()), definite, "{error}");
            assert_eq!(
                matches!(outcome, Err(ReleaseError::Uncertain(_))),
                !definite
            );
            // The workspace stays reserved for the pod.
            assert_eq!(harness.gate.check(&fixtures().0).await, Ok(true));
        }
    }

    #[tokio::test]
    async fn an_unusable_pod_or_claim_is_never_released() {
        let changes: &[fn(&mut Value, &mut Value)] = &[
            |_, c| c["spec"]["storageClassName"] = json!("other-storage"),
            |p, _| p["metadata"]["resourceVersion"] = json!(""),
            |p, _| p["metadata"]["annotations"] = json!("bad"),
            |p, _| p["spec"]["schedulingGates"] = json!("bad"),
            |p, _| p["spec"] = json!(null),
        ];
        for (index, change) in changes.iter().enumerate() {
            let harness = harness();
            let (mut pod, mut claim) = fixtures();
            change(&mut pod, &mut claim);
            harness.kube.set_pod(&pod);
            harness.kube.set(CLAIM, claim);
            assert!(rejected(release(&harness).await), "case {index}");
            assert_eq!(patches(&harness), 0);
            assert_eq!(*harness.store.writes.lock().unwrap(), 0);
        }
        // A deleting pod and a pod without our gate are skipped.
        let harness = harness();
        let (pod, _) = fixtures();
        let mut deleting = pod.clone();
        deleting["metadata"]["deletionTimestamp"] = json!("now");
        for pod in [deleting, released(&pod)] {
            harness.kube.set_pod(&pod);
            release(&harness).await.unwrap();
        }
        assert_eq!(patches(&harness), 0);
        for list in [
            json!({}),
            json!({"items": [], "metadata": {"continue": "next"}}),
        ] {
            harness.kube.set(FACTORY_PODS, list);
            assert!(rejected(release(&harness).await));
            assert!(harness.gate.has_gated_pods().await.is_err());
        }
    }

    #[tokio::test]
    async fn gated_pods_are_found() {
        let harness = harness();
        assert_eq!(harness.gate.has_gated_pods().await, Ok(true));
        harness.kube.set_pod(&released(&fixtures().0));
        assert_eq!(harness.gate.has_gated_pods().await, Ok(false));
        for item in [
            json!(null),
            json!({"spec": null}),
            json!({"spec": {"schedulingGates": [1]}}),
        ] {
            harness.kube.set(FACTORY_PODS, json!({"items": [item]}));
            assert!(harness.gate.has_gated_pods().await.is_err());
        }
    }

    // --- the webhook's checks ---

    #[tokio::test]
    async fn binding_needs_an_ungated_pod_with_the_same_uid_and_a_reservation() {
        let harness = harness();
        let gate = &harness.gate;
        assert_eq!(gate.can_bind("run-df-1-1", "pod-uid").await, Ok(false));
        harness.kube.set_pod(&released(&fixtures().0));
        assert_eq!(gate.can_bind("run-df-1-1", "pod-uid").await, Ok(false));
        harness.kube.set_pod(&fixtures().0);
        release(&harness).await.unwrap();
        assert_eq!(gate.can_bind("run-df-1-1", "pod-uid").await, Ok(false));
        harness.kube.set_pod(&released(&fixtures().0));
        assert_eq!(gate.can_bind("run-df-1-1", "pod-uid").await, Ok(true));
        assert_eq!(gate.can_bind("run-df-1-1", "old-uid").await, Ok(false));
        assert!(gate.can_bind("missing", "pod-uid").await.is_err());
        // The name comes from the request and must not change the path.
        assert!(gate
            .can_bind("../pods/run-df-1-1", "pod-uid")
            .await
            .is_err());
        assert_eq!(
            harness.kube.gets.lock().unwrap().last().unwrap(),
            &format!("{PODS}/..%2Fpods%2Frun-df-1-1")
        );
    }

    #[tokio::test]
    async fn the_release_proof_must_match_the_live_release() {
        let harness = harness();
        let pod = released(&fixtures().0);
        assert_eq!(harness.gate.can_release(&pod).await, Ok(false));
        release(&harness).await.unwrap();
        assert_eq!(harness.gate.can_release(&pod).await, Ok(true));
        for token in [
            json!("2:coordinator:anchor"),
            json!("3:other:anchor"),
            json!("3:coordinator:other"),
            json!(3),
        ] {
            let mut pod = pod.clone();
            pod["metadata"]["annotations"][RELEASE_TOKEN] = token;
            assert_eq!(harness.gate.can_release(&pod).await, Ok(false));
        }
        let (_, mut claim) = fixtures();
        claim["metadata"]["uid"] = json!("replacement-claim");
        harness.kube.set(CLAIM, claim);
        assert_eq!(harness.gate.can_release(&pod).await, Ok(false));
    }

    #[tokio::test]
    async fn a_claim_is_deleted_only_when_no_pod_can_use_it() {
        let harness = harness();
        let (_, claim) = fixtures();
        let volume = |source: Value| json!({"items": [{"spec": {"volumes": [source]}}]});
        for (list, allowed) in [
            (json!({"items": []}), true),
            (
                volume(json!({"persistentVolumeClaim": {"claimName": "task-other"}})),
                true,
            ),
            (
                volume(json!({"persistentVolumeClaim": {"claimName": "task-df-1"}})),
                false,
            ),
            (volume(json!({"ephemeral": {}})), false),
        ] {
            harness.kube.set(PODS, list);
            assert_eq!(harness.gate.can_delete_workspace(&claim).await, Ok(allowed));
        }
        for list in [
            json!({}),
            json!({"items": [], "metadata": {"continue": "next-page"}}),
            volume(json!({"persistentVolumeClaim": {}})),
            json!({"items": [{"spec": {"volumes": "bad"}}]}),
            json!({"items": [{}]}),
        ] {
            harness.kube.set(PODS, list);
            assert!(harness.gate.can_delete_workspace(&claim).await.is_err());
        }
        harness.kube.fail(PODS, ApiError::Other("down".to_string()));
        assert!(harness.gate.can_delete_workspace(&claim).await.is_err());
        assert!(harness.gate.can_delete_workspace(&json!({})).await.is_err());
    }

    #[tokio::test]
    async fn the_admission_configuration_must_be_fail_closed_and_complete() {
        let (paths, good) = admission_configuration();
        let harness = harness();
        let set = |index: usize, value: &Value| harness.kube.set(&paths[index], value.clone());
        set(0, &good[0]);
        set(1, &good[1]);
        assert_eq!(harness.gate.verify_admission().await, Ok(()));
        let changes: &[fn(&mut Value)] = &[
            |h| h["failurePolicy"] = json!("Ignore"),
            |h| h["matchConditions"] = json!([{"name": "x", "expression": "false"}]),
            |h| h["objectSelector"] = json!({"matchLabels": {"a": "b"}}),
            |h| h["namespaceSelector"] = json!({}),
            |h| h["namespaceSelector"]["matchExpressions"] = json!([{"key": "a"}]),
            |h| h["clientConfig"]["service"]["name"] = json!("other"),
            |h| h["clientConfig"]["service"]["namespace"] = json!("other"),
            |h| h["clientConfig"]["service"]["path"] = json!("/other"),
            |h| h["clientConfig"]["service"]["port"] = json!(8443),
            |h| h["clientConfig"]["caBundle"] = json!(""),
            |h| h["rules"] = json!("bad"),
            |h| drop(h["rules"].as_array_mut().unwrap().remove(0)),
            |h| drop(h["rules"].as_array_mut().unwrap().pop()),
            |h| h["rules"][0]["operations"] = json!([]),
            |h| h["rules"][0]["scope"] = json!("Cluster"),
            |h| h["rules"][0]["apiGroups"] = json!(["apps"]),
            |h| h["rules"][0]["apiVersions"] = json!(["v2"]),
        ];
        for index in [0, 1] {
            for (case, change) in changes.iter().enumerate() {
                let mut bad = good[index].clone();
                change(&mut bad["webhooks"][0]);
                set(index, &bad);
                assert!(
                    harness.gate.verify_admission().await.is_err(),
                    "configuration {index}, case {case}"
                );
            }
            let mut two = good[index].clone();
            let copy = two["webhooks"][0].clone();
            push(&mut two, "/webhooks", copy);
            set(index, &two);
            assert!(harness.gate.verify_admission().await.is_err());
            harness.kube.remove(&paths[index]);
            assert!(harness.gate.verify_admission().await.is_err());
            // The defaults of the API server are fail-closed too.
            let mut defaults = good[index].clone();
            remove(&mut defaults, "/webhooks/0", "failurePolicy");
            remove(&mut defaults, "/webhooks/0/clientConfig/service", "port");
            defaults["webhooks"][0]["objectSelector"] = json!({});
            set(index, &defaults);
            assert_eq!(harness.gate.verify_admission().await, Ok(()));
        }
    }

    #[test]
    fn incomplete_settings_are_rejected_at_startup() {
        let nodes = |nodes: &[&str]| {
            let nodes = nodes.iter().map(|node| node.to_string()).collect();
            AdmissionSettings {
                nodes,
                ..settings()
            }
        };
        for bad in [
            nodes(&[]),
            nodes(&["desktop", "desktop"]),
            nodes(&["desktop", ""]),
            AdmissionSettings {
                namespace: String::new(),
                ..settings()
            },
            AdmissionSettings {
                instance: String::new(),
                ..settings()
            },
            AdmissionSettings {
                storage_class: String::new(),
                ..settings()
            },
        ] {
            let harness = harness();
            let kubernetes = kubernetes_nodes(&settings());
            assert!(SandboxGate::new(harness.kube, harness.store, bad, kubernetes).is_err());
        }
        for kubernetes in [vec![], vec!["same".to_string(); 2]] {
            let harness = harness();
            assert!(SandboxGate::new(harness.kube, harness.store, settings(), kubernetes).is_err());
        }
    }
}
