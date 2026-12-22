//! Fail-closed admission webhook for the Dark Factory sandbox namespace
//! (stage 5).
//!
//! `/mutate` adds the scheduling gate to every new pod and the single-pod
//! access mode to every task claim. `/validate` enforces both, lets only the
//! wake controller remove the gate, and allows a binding only for an ungated
//! pod with a reserved workspace. A review that cannot be decided in time is
//! denied: a definite answer, unlike the HTTP error for an unreadable review or
//! the API server's own timeout, which both fail the request with a 500.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::StatusCode;
use axum::middleware::{from_fn, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use base64::prelude::{Engine as _, BASE64_STANDARD};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{crypto::aws_lc_rs, ServerConfig};
use tokio_rustls::TlsAcceptor;

use crate::workspace::{
    field_is, has_gate, is_set, non_empty, optional_list, optional_object, workspace_security,
    AdmissionSettings, SandboxGate, GATE,
};

const CONTROLLER: &str = "system:serviceaccount:wol-proxy:wol-proxy";
const MAX_BODY: usize = 1024 * 1024;
const TLS_RELOAD: Duration = Duration::from_secs(300);
/// Shorter than the `timeoutSeconds` of the webhook configurations (5).
const REVIEW_TIMEOUT: Duration = Duration::from_secs(3);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The body and the answer of one request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// It also ends idle connections. Longer than the API server keeps them (90 s):
/// closing one just as it is used again would fail that request.
const HEADER_TIMEOUT: Duration = Duration::from_secs(120);

const UNDECIDED: &str = "the admission checks are unavailable; try again";

/// `Ok`: allowed, with the JSON patch operations (none: unchanged).
/// `Err`: denied with this message.
type Verdict = Result<Vec<Value>, &'static str>;

fn respond(uid: &str, verdict: Verdict) -> Value {
    let mut response = json!({"uid": uid, "allowed": verdict.is_ok()});
    match verdict {
        Err(message) => response["status"] = json!({"message": message}),
        Ok(patch) if patch.is_empty() => {}
        Ok(patch) => {
            response["patchType"] = json!("JSONPatch");
            response["patch"] = json!(BASE64_STANDARD.encode(json!(patch).to_string()));
        }
    }
    json!({"apiVersion": "admission.k8s.io/v1", "kind": "AdmissionReview", "response": response})
}

/// The requested object is a core/v1 `resource` in `namespace`.
fn targets(request: &Value, namespace: &str, resource: &str) -> bool {
    let target = &request["resource"];
    field_is(request, "namespace", namespace)
        && target.get("group").is_none_or(|group| group == "")
        && field_is(target, "version", "v1")
        && field_is(target, "resource", resource)
}

fn protected_pod(pod: &Value) -> Option<bool> {
    let (meta, spec) = (
        optional_object(pod, "metadata")?,
        optional_object(pod, "spec")?,
    );
    let labels = optional_object(meta, "labels")?;
    if field_is(labels, "app.kubernetes.io/managed-by", "dark-factory")
        || has_label(labels, |key| key.starts_with("dark-factory.io/"))
    {
        return Some(true);
    }
    Some(optional_list(spec, "volumes")?.iter().any(|volume| {
        volume
            .get("persistentVolumeClaim")
            .and_then(|claim| non_empty(claim, "claimName"))
            .is_some_and(|name| name.starts_with("task-"))
    }))
}

fn has_label(labels: &Value, matches: impl Fn(&str) -> bool) -> bool {
    labels
        .as_object()
        .is_some_and(|labels| labels.keys().any(|key| matches(key)))
}

fn review_pod(request: &Value, namespace: &str, mutate: bool) -> Verdict {
    const MALFORMED: &str = "invalid scheduling gates";
    if !targets(request, namespace, "pods") || is_set(request, "subResource") {
        return Err("unexpected admission target");
    }
    let create = field_is(request, "operation", "CREATE");
    let update = field_is(request, "operation", "UPDATE");
    let pod = &request["object"];
    let spec = &pod["spec"];
    if !spec.is_object() {
        return Err("invalid pod");
    }
    let current = optional_list(spec, "schedulingGates").ok_or(MALFORMED)?;
    let old = &request["oldObject"];
    let protected = protected_pod(pod).ok_or(MALFORMED)?
        || (update && old.is_object() && protected_pod(old).ok_or(MALFORMED)?);
    let mut patch = Vec::new();
    if protected {
        let allow_missing = create && mutate;
        if !workspace_security(spec, allow_missing) {
            return Err("sandbox workspace security context is incompatible");
        }
        if allow_missing && spec["securityContext"]["fsGroupChangePolicy"].is_null() {
            patch.push(
                json!({"op": "add", "path": "/spec/securityContext/fsGroupChangePolicy",
                              "value": "OnRootMismatch"}),
            );
        }
    }
    if create {
        if is_set(spec, "nodeName") {
            return Err("pre-bound sandbox pods are not permitted");
        }
        if has_gate(current) {
            return Ok(patch);
        }
        if !mutate {
            return Err("desktop scheduling gate is required");
        }
        patch.push(if spec.get("schedulingGates").is_some() {
            json!({"op": "add", "path": "/spec/schedulingGates/-", "value": {"name": GATE}})
        } else {
            json!({"op": "add", "path": "/spec/schedulingGates", "value": [{"name": GATE}]})
        });
        return Ok(patch);
    }
    if update && !mutate {
        let old_spec = &old["spec"];
        if !old_spec.is_object() {
            return Err("old pod is required");
        }
        let empty = json!("");
        if spec.get("nodeName").unwrap_or(&empty) != old_spec.get("nodeName").unwrap_or(&empty) {
            return Err("direct node assignment is not permitted");
        }
        let old_gates = optional_list(old_spec, "schedulingGates").ok_or(MALFORMED)?;
        if has_gate(old_gates) && !has_gate(current) {
            if request["userInfo"]["username"] != CONTROLLER {
                return Err("only the wake controller can remove the desktop gate");
            }
            if !current.iter().eq(old_gates
                .iter()
                .filter(|gate| !field_is(gate, "name", GATE)))
            {
                return Err("the wake controller may only remove the desktop gate");
            }
        }
        return Ok(patch);
    }
    Err("unsupported admission operation")
}

/// Is this claim a task workspace, by name or by label?
fn protected_workspace(meta: &Value) -> bool {
    let labels = &meta["labels"];
    non_empty(meta, "name").is_some_and(|name| name.starts_with("task-"))
        || field_is(labels, "app.kubernetes.io/managed-by", "dark-factory")
        || labels.get("dark-factory.io/instance").is_some()
        || labels.get("dark-factory.io/task-key").is_some()
}

/// The claim carries our labels and storage class and is named after its task.
fn own_workspace(claim: &Value, settings: &AdmissionSettings) -> bool {
    let (meta, labels) = (&claim["metadata"], &claim["metadata"]["labels"]);
    field_is(labels, "app.kubernetes.io/managed-by", "dark-factory")
        && field_is(labels, "dark-factory.io/instance", &settings.instance)
        && non_empty(labels, "dark-factory.io/task-key").is_some_and(|key| {
            key.is_ascii() && field_is(meta, "name", &format!("task-{}", key.to_ascii_lowercase()))
        })
        && field_is(&claim["spec"], "storageClassName", &settings.storage_class)
}

fn access_mode_is(claim: &Value, mode: &str) -> bool {
    claim["spec"]["accessModes"] == json!([mode])
}

/// The claim has a spec, a name and well-formed labels.
fn well_formed(claim: &Value) -> bool {
    non_empty(&claim["metadata"], "name").is_some()
        && optional_object(&claim["metadata"], "labels").is_some()
}

fn review_workspace(request: &Value, settings: &AdmissionSettings, mutate: bool) -> Verdict {
    let operation = request["operation"].as_str().unwrap_or_default();
    let delete = operation == "DELETE";
    let claim = &request[if delete { "oldObject" } else { "object" }];
    if !targets(request, &settings.namespace, "persistentvolumeclaims")
        || !["CREATE", "UPDATE", "DELETE"].contains(&operation)
        || (mutate && delete)
        || is_set(request, "subResource")
        || !claim.is_object()
    {
        return Err("unexpected workspace admission target");
    }
    let meta = &claim["metadata"];
    if !meta.is_object() || !claim["spec"].is_object() {
        return Err("invalid workspace claim");
    }
    if !well_formed(claim) {
        return Err("invalid workspace identity");
    }
    let protected = protected_workspace(meta);
    if delete {
        if protected
            && (settings.delete_actor.is_empty()
                || !field_is(&request["userInfo"], "username", &settings.delete_actor)
                || non_empty(meta, "uid").is_none()
                || !own_workspace(claim, settings)
                || !access_mode_is(claim, "ReadWriteOncePod"))
        {
            return Err("workspace deletion is not authorized or claim is incompatible");
        }
        return Ok(Vec::new());
    }
    if operation == "UPDATE" {
        let old = &request["oldObject"];
        let old_meta = &old["metadata"];
        if !old_meta.is_object() || !old["spec"].is_object() {
            return Err("old workspace claim is required");
        }
        if !well_formed(old) {
            return Err("invalid old workspace identity");
        }
        let old_protected = protected_workspace(old_meta);
        let (labels, old_labels) = (&meta["labels"], &old_meta["labels"]);
        if (old_protected || protected)
            && (!old_protected
                || !protected
                || old_meta["name"] != meta["name"]
                || !field_is(old_labels, "app.kubernetes.io/managed-by", "dark-factory")
                || !field_is(old_labels, "dark-factory.io/instance", &settings.instance)
                || !is_set(old_labels, "dark-factory.io/task-key")
                || old_labels["dark-factory.io/task-key"] != labels["dark-factory.io/task-key"]
                || !field_is(&old["spec"], "storageClassName", &settings.storage_class)
                || !access_mode_is(old, "ReadWriteOncePod"))
        {
            return Err("existing workspace is incompatible or identity changed");
        }
    }
    if !protected {
        return Ok(Vec::new());
    }
    if !own_workspace(claim, settings) {
        return Err("invalid workspace identity or storage class");
    }
    if mutate && access_mode_is(claim, "ReadWriteOnce") {
        return Ok(vec![
            json!({"op": "replace", "path": "/spec/accessModes", "value": ["ReadWriteOncePod"]}),
        ]);
    }
    if access_mode_is(claim, "ReadWriteOncePod") {
        return Ok(Vec::new());
    }
    Err("single-pod workspace access is required")
}

/// The static checks of a binding; returns the pod name and uid to look up.
fn review_binding<'a>(
    request: &'a Value,
    settings: &AdmissionSettings,
    kubernetes_nodes: &[String],
) -> Result<(&'a str, &'a str), &'static str> {
    let binding = &request["object"];
    let legacy =
        targets(request, &settings.namespace, "bindings") && !is_set(request, "subResource");
    let subresource = targets(request, &settings.namespace, "pods")
        && field_is(request, "subResource", "binding");
    if !field_is(request, "operation", "CREATE") || !(legacy || subresource) || !binding.is_object()
    {
        return Err("unexpected binding request");
    }
    // Kubernetes strips UID preconditions from legacy /bindings admission requests.
    if legacy {
        return Err("legacy binding is not permitted");
    }
    let meta = optional_object(binding, "metadata").ok_or("invalid binding metadata")?;
    let target = &binding["target"];
    if !field_is(target, "kind", "Node")
        || !kubernetes_nodes
            .iter()
            .any(|node| field_is(target, "name", node))
    {
        return Err("binding must target a designated sandbox worker");
    }
    let source = if is_set(request, "name") {
        request
    } else {
        meta
    };
    let name = non_empty(source, "name")
        .filter(|name| !is_set(meta, "name") || field_is(meta, "name", name))
        .ok_or("binding pod name is missing or inconsistent")?;
    let uid = non_empty(meta, "uid").ok_or("binding pod UID is required")?;
    let labels = optional_object(meta, "labels");
    if labels.is_none_or(|labels| {
        has_label(labels, |key| {
            key == "app.kubernetes.io/managed-by" || key.starts_with("dark-factory.io/")
        })
    }) {
        return Err("binding cannot change workspace identity labels");
    }
    Ok((name, uid))
}

/// Did this update remove the desktop gate? Only for an allowed pod update.
fn removes_gate(request: &Value) -> bool {
    let gated = |pod: &Value| optional_list(&pod["spec"], "schedulingGates").is_some_and(has_gate);
    gated(&request["oldObject"]) && !gated(&request["object"])
}

/// Decide one AdmissionReview. `Err`: it cannot be decided.
async fn review(gate: &SandboxGate, body: &Value, mutate: bool) -> Result<Value, String> {
    let request = &body["request"];
    let Some(uid) = request["uid"].as_str() else {
        return Err("invalid admission request".to_string());
    };
    let settings = gate.settings();
    let resource = &request["resource"];
    let verdict = if field_is(resource, "resource", "persistentvolumeclaims") {
        let verdict = review_workspace(request, settings, mutate);
        let claim = &request["oldObject"];
        if verdict.is_ok()
            && field_is(request, "operation", "DELETE")
            && protected_workspace(&claim["metadata"])
            && !gate.can_delete_workspace(claim).await?
        {
            Err("workspace is in use or deletion checks are unavailable")
        } else {
            verdict
        }
    } else if !mutate
        && (field_is(request, "subResource", "binding")
            || field_is(resource, "resource", "bindings"))
    {
        match review_binding(request, settings, gate.kubernetes_nodes()) {
            Err(message) => Err(message),
            Ok((name, uid)) if gate.can_bind(name, uid).await? => Ok(Vec::new()),
            Ok(_) => Err("desktop scheduling gate is still present"),
        }
    } else {
        let verdict = review_pod(request, &settings.namespace, mutate);
        if verdict.is_ok()
            && !mutate
            && field_is(request, "operation", "UPDATE")
            && removes_gate(request)
            && !gate.can_release(&request["object"]).await?
        {
            Err("gate release lacks the current durable reservation")
        } else {
            verdict
        }
    };
    Ok(respond(uid, verdict))
}

async fn handle(gate: &SandboxGate, body: &[u8], mutate: bool) -> Response {
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    let outcome = tokio::time::timeout(REVIEW_TIMEOUT, review(gate, &body, mutate))
        .await
        .unwrap_or_else(|_| Err("timed out".to_string()));
    let err = match outcome {
        Ok(review) => return Json(review).into_response(),
        Err(err) => err,
    };
    tracing::warn!("cannot decide an admission review: {err}");
    match body["request"]["uid"].as_str() {
        Some(uid) => Json(respond(uid, Err(UNDECIDED))).into_response(),
        // HTTP failure is fail-closed too.
        None => (StatusCode::BAD_REQUEST, "invalid admission review").into_response(),
    }
}

pub fn router(gate: Arc<SandboxGate>) -> Router {
    let mutate = |State(gate): State<Arc<SandboxGate>>, body: Bytes| async move {
        handle(&gate, &body, true).await
    };
    let validate = |State(gate): State<Arc<SandboxGate>>, body: Bytes| async move {
        handle(&gate, &body, false).await
    };
    Router::new()
        .route("/mutate", post(mutate))
        .route("/validate", post(validate))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(from_fn(|request: Request, next: Next| async move {
            tokio::time::timeout(REQUEST_TIMEOUT, next.run(request))
                .await
                .unwrap_or_else(|_| StatusCode::REQUEST_TIMEOUT.into_response())
        }))
        .with_state(gate)
}

fn load_tls(settings: &AdmissionSettings) -> Result<TlsAcceptor, String> {
    let error =
        |err: &dyn std::fmt::Display| format!("cannot load the admission certificate: {err}");
    let certs = CertificateDer::pem_file_iter(Path::new(&settings.cert_path))
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|err| error(&err))?;
    let key =
        PrivateKeyDer::from_pem_file(Path::new(&settings.key_path)).map_err(|err| error(&err))?;
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|err| error(&err))?
        .with_no_client_auth()
        // Also checks that the key belongs to the certificate.
        .with_single_cert(certs, key)
        .map_err(|err| error(&err))?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Serve the webhook over HTTPS until the task is aborted.
pub async fn serve(gate: Arc<SandboxGate>) -> Result<(), String> {
    let listen = &gate.settings().listen;
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|err| format!("cannot bind the admission listener {listen}: {err}"))?;
    serve_on(listener, gate, TLS_RELOAD).await
}

async fn serve_on(
    listener: TcpListener,
    gate: Arc<SandboxGate>,
    reload_every: Duration,
) -> Result<(), String> {
    let mut acceptor = load_tls(gate.settings())?;
    let app = router(Arc::clone(&gate));
    let mut reload = tokio::time::interval(reload_every);
    reload.reset(); // The first tick would fire at once.
    loop {
        let stream = tokio::select! {
            _ = reload.tick() => {
                match load_tls(gate.settings()) {
                    Ok(fresh) => acceptor = fresh,
                    Err(err) => tracing::warn!("keeping the previous certificate: {err}"),
                }
                continue;
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(err) => {
                    // For example out of file descriptors: do not spin.
                    tracing::warn!("admission accept failed: {err}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            },
        };
        let (acceptor, app) = (acceptor.clone(), app.clone());
        tokio::spawn(async move {
            let handshake = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream));
            let Ok(Ok(stream)) = handshake.await else {
                tracing::debug!("admission TLS handshake failed");
                return;
            };
            serve_connection(stream, app).await;
        });
    }
}

async fn serve_connection(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    app: Router,
) {
    // Detecting the protocol version would wait for the first bytes forever.
    let mut builder = Builder::new(TokioExecutor::new()).http1_only();
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT);
    if let Err(err) = builder
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(app))
        .await
    {
        tracing::debug!("admission connection ended: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::testing::*;
    use crate::workspace::ApiError;

    fn request(kind: &str, operation: &str, object: Value, old: Value, user: &str) -> Value {
        json!({"request": {
            "uid": "request-1", "operation": operation, "namespace": "sandboxes",
            "resource": {"group": "", "version": "v1", "resource": kind},
            "object": object, "oldObject": old, "userInfo": {"username": user},
        }})
    }

    fn pod_request(operation: &str, pod: Value, old: Value, user: &str) -> Value {
        request("pods", operation, pod, old, user)
    }

    /// Post the body; `Err` is the status of a review that was not decided.
    async fn post_review(
        harness: &Harness,
        body: &Value,
        mutate: bool,
    ) -> Result<Value, StatusCode> {
        let response = handle(&harness.gate, body.to_string().as_bytes(), mutate).await;
        if response.status() != StatusCode::OK {
            return Err(response.status());
        }
        let bytes = axum::body::to_bytes(response.into_body(), MAX_BODY)
            .await
            .unwrap();
        let review: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(review["apiVersion"], "admission.k8s.io/v1");
        assert_eq!(review["response"]["uid"], "request-1");
        Ok(review["response"].clone())
    }

    async fn allowed(harness: &Harness, body: &Value, mutate: bool) -> bool {
        post_review(harness, body, mutate).await.unwrap()["allowed"] == true
    }

    async fn message(harness: &Harness, body: &Value, mutate: bool) -> String {
        let response = post_review(harness, body, mutate).await.unwrap();
        assert_eq!(response["allowed"], false);
        response["status"]["message"].as_str().unwrap().to_string()
    }

    /// The JSON patch of an allowed review; null when there is none.
    async fn patch(harness: &Harness, body: &Value) -> Value {
        let response = post_review(harness, body, true).await.unwrap();
        assert_eq!(response["allowed"], true);
        match response["patch"].as_str() {
            None => Value::Null,
            Some(patch) => {
                assert_eq!(response["patchType"], "JSONPatch");
                serde_json::from_slice(&BASE64_STANDARD.decode(patch).unwrap()).unwrap()
            }
        }
    }

    fn api_calls(harness: &Harness) -> usize {
        harness.kube.gets.lock().unwrap().len()
    }

    // --- pods ---

    #[tokio::test]
    async fn create_adds_the_gate_once() {
        let harness = harness();
        let create = |spec: Value| pod_request("CREATE", json!({"spec": spec}), Value::Null, "x");
        assert_eq!(
            patch(&harness, &create(json!({}))).await,
            json!([{"op": "add", "path": "/spec/schedulingGates", "value": [{"name": GATE}]}])
        );
        assert_eq!(
            patch(
                &harness,
                &create(json!({"schedulingGates": [{"name": "other.example/gate"}]}))
            )
            .await,
            json!([{"op": "add", "path": "/spec/schedulingGates/-", "value": {"name": GATE}}])
        );
        let gated = create(json!({"schedulingGates": [{"name": GATE}]}));
        assert_eq!(patch(&harness, &gated).await, Value::Null);
        assert!(allowed(&harness, &gated, false).await);
        assert_eq!(
            message(&harness, &create(json!({})), false).await,
            "desktop scheduling gate is required"
        );
        assert_eq!(
            message(&harness, &create(json!({"nodeName": "desktop"})), true).await,
            "pre-bound sandbox pods are not permitted"
        );
        for gates in [json!("bad"), json!(null), json!([1])] {
            let body = create(json!({"schedulingGates": gates}));
            assert_eq!(
                message(&harness, &body, true).await,
                "invalid scheduling gates"
            );
        }
    }

    #[tokio::test]
    async fn unexpected_targets_are_denied() {
        let harness = harness();
        let good = pod_request("CREATE", json!({"spec": {}}), Value::Null, "x");
        for (pointer, value) in [
            ("/request/namespace", json!("different")),
            ("/request/resource/group", json!("apps")),
            ("/request/resource/version", json!("v2")),
            ("/request/resource/resource", json!("secrets")),
            ("/request/operation", json!("DELETE")),
            ("/request/object", json!(null)),
        ] {
            let mut body = good.clone();
            *body.pointer_mut(pointer).unwrap() = value;
            assert!(!allowed(&harness, &body, true).await, "{pointer}");
        }
        let mut body = good;
        body["request"]["subResource"] = json!("status");
        assert_eq!(
            message(&harness, &body, true).await,
            "unexpected admission target"
        );
    }

    #[tokio::test]
    async fn an_undecidable_review_is_an_http_error() {
        let harness = harness();
        for body in [
            json!({}),
            json!([]),
            json!({"request": []}),
            json!({"request": {"uid": 1}}),
            json!({"request": {"resource": {"resource": "persistentvolumeclaims"}}}),
        ] {
            for mutate in [true, false] {
                assert_eq!(
                    post_review(&harness, &body, mutate).await,
                    Err(StatusCode::BAD_REQUEST)
                );
            }
        }
        assert_eq!(
            handle(&harness.gate, b"not json", true).await.status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn an_update_cannot_assign_a_node_or_touch_foreign_gates() {
        let harness = harness();
        let gates = |gates: Value| json!({"spec": {"schedulingGates": gates}});
        let old = gates(json!([{"name": GATE}, {"name": "other.example/gate"}]));
        let mut assigned = old.clone();
        assigned["spec"]["nodeName"] = json!("desktop");
        let update = |new: Value, user: &str| pod_request("UPDATE", new, old.clone(), user);
        assert_eq!(
            message(&harness, &update(assigned, CONTROLLER), false).await,
            "direct node assignment is not permitted"
        );
        let removed = gates(json!([{"name": "other.example/gate"}]));
        assert_eq!(
            message(&harness, &update(removed.clone(), "x"), false).await,
            "only the wake controller can remove the desktop gate"
        );
        assert_eq!(
            message(&harness, &update(json!({"spec": {}}), CONTROLLER), false).await,
            "the wake controller may only remove the desktop gate"
        );
        // The static checks pass, but there is no release token.
        assert_eq!(
            message(&harness, &update(removed, CONTROLLER), false).await,
            "gate release lacks the current durable reservation"
        );
        assert!(allowed(&harness, &update(old.clone(), "x"), false).await);
        assert_eq!(
            message(
                &harness,
                &pod_request("UPDATE", old.clone(), Value::Null, "x"),
                false
            )
            .await,
            "old pod is required"
        );
        assert_eq!(
            message(&harness, &update(old.clone(), "x"), true).await,
            "unsupported admission operation"
        );
    }

    // --- the workspace security context ---

    #[tokio::test]
    async fn a_missing_group_policy_is_added_by_the_mutation_only() {
        let harness = harness();
        let (mut pod, _) = fixtures();
        let create = |pod: &Value| pod_request("CREATE", pod.clone(), Value::Null, CONTROLLER);
        assert_eq!(patch(&harness, &create(&pod)).await, Value::Null);
        assert!(allowed(&harness, &create(&pod), false).await);
        let policy = json!({"op": "add", "path": "/spec/securityContext/fsGroupChangePolicy",
                            "value": "OnRootMismatch"});
        pod["spec"]["securityContext"]["fsGroupChangePolicy"] = Value::Null;
        assert_eq!(patch(&harness, &create(&pod)).await, json!([policy]));
        assert!(!allowed(&harness, &create(&pod), false).await);
        remove(&mut pod, "/spec/securityContext", "fsGroupChangePolicy");
        assert_eq!(patch(&harness, &create(&pod)).await, json!([policy]));
        assert!(!allowed(&harness, &create(&pod), false).await);
        remove(&mut pod, "/spec", "schedulingGates");
        assert_eq!(
            patch(&harness, &create(&pod)).await,
            json!([policy, {"op": "add", "path": "/spec/schedulingGates", "value": [{"name": GATE}]}])
        );
    }

    #[tokio::test]
    async fn an_incompatible_security_context_is_rejected() {
        let harness = harness();
        let changes: &[fn(&mut Value)] = &[
            |s| s["securityContext"]["fsGroupChangePolicy"] = json!("Always"),
            |s| s["securityContext"]["fsGroup"] = json!(42),
            |s| s["securityContext"]["fsGroup"] = json!(1000.0),
            |s| remove(s, "/securityContext", "fsGroup"),
            |s| s["securityContext"]["runAsUser"] = json!(0),
            |s| s["securityContext"]["runAsGroup"] = json!(0),
            |s| s["securityContext"]["runAsNonRoot"] = json!(false),
            |s| remove(s, "", "securityContext"),
            |s| s["securityContext"] = json!("bad"),
            |s| s["containers"] = json!("bad"),
            |s| s["containers"] = json!([{"securityContext": "bad"}]),
        ];
        for (index, change) in changes.iter().enumerate() {
            let (old, _) = fixtures();
            let mut pod = old.clone();
            change(&mut pod["spec"]);
            for mutate in [true, false] {
                let body = pod_request("CREATE", pod.clone(), Value::Null, CONTROLLER);
                assert_eq!(
                    message(&harness, &body, mutate).await,
                    "sandbox workspace security context is incompatible",
                    "case {index}"
                );
            }
            // Removing the labels in the same update does not help.
            pod["metadata"]["labels"] = json!({});
            pod["spec"]["volumes"] = json!([]);
            let body = pod_request("UPDATE", pod, old, CONTROLLER);
            assert!(!allowed(&harness, &body, false).await, "case {index}");
        }
        for field in ["containers", "initContainers", "ephemeralContainers"] {
            for (security, ok) in [
                (json!({"runAsUser": 0}), false),
                (json!({"runAsGroup": 0}), false),
                (json!({"runAsNonRoot": false}), false),
                (json!({"runAsUser": true}), false),
                (json!({"runAsGroup": "1000"}), false),
                (
                    json!({"runAsUser": 1000, "runAsGroup": 1000, "runAsNonRoot": true}),
                    true,
                ),
                (json!(null), true),
            ] {
                let (mut pod, _) = fixtures();
                pod["spec"][field] = json!([{"name": "probe", "securityContext": security}]);
                let body = pod_request("CREATE", pod, Value::Null, CONTROLLER);
                for mutate in [true, false] {
                    assert_eq!(
                        allowed(&harness, &body, mutate).await,
                        ok,
                        "{field} {security}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn an_unlabelled_pod_with_a_task_claim_is_protected() {
        let harness = harness();
        let (mut pod, _) = fixtures();
        pod["metadata"]["labels"] = json!({});
        pod["spec"]["securityContext"]["fsGroupChangePolicy"] = json!("Always");
        let create = |pod: &Value| pod_request("CREATE", pod.clone(), Value::Null, "x");
        assert!(!allowed(&harness, &create(&pod), true).await);
        for (pointer, value) in [
            ("/metadata", json!("bad")),
            ("/metadata/labels", json!("bad")),
            ("/spec/volumes", json!("bad")),
        ] {
            let mut bad = pod.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            assert!(!allowed(&harness, &create(&bad), true).await, "{pointer}");
        }
        let unrelated =
            json!({"metadata": {"name": "x"}, "spec": {"schedulingGates": [{"name": GATE}]}});
        assert_eq!(patch(&harness, &create(&unrelated)).await, Value::Null);
        assert!(allowed(&harness, &create(&unrelated), false).await);
    }

    // --- task claims ---

    fn claim_with(pointer: &str, value: Value) -> Value {
        let (_, mut claim) = fixtures();
        *claim.pointer_mut(pointer).unwrap() = value;
        claim
    }

    fn claim_request(operation: &str, claim: Value, old: Value) -> Value {
        request(
            "persistentvolumeclaims",
            operation,
            claim,
            old,
            DELETE_ACTOR,
        )
    }

    #[tokio::test]
    async fn a_task_claim_gets_single_pod_access() {
        let harness = harness();
        let (_, safe) = fixtures();
        let shared = claim_with("/spec/accessModes", json!(["ReadWriteOnce"]));
        let replace = json!([{"op": "replace", "path": "/spec/accessModes",
                              "value": ["ReadWriteOncePod"]}]);
        let create = claim_request("CREATE", shared.clone(), Value::Null);
        assert_eq!(patch(&harness, &create).await, replace);
        assert_eq!(
            message(&harness, &create, false).await,
            "single-pod workspace access is required"
        );
        assert!(
            allowed(
                &harness,
                &claim_request("CREATE", safe.clone(), Value::Null),
                false
            )
            .await
        );
        // Dark Factory applies its own manifest again.
        let update = claim_request("UPDATE", shared, safe);
        assert_eq!(patch(&harness, &update).await, replace);
    }

    #[tokio::test]
    async fn an_invalid_task_claim_is_rejected() {
        let harness = harness();
        for (pointer, value) in [
            ("/spec/storageClassName", json!("other-storage")),
            ("/spec/accessModes", json!(["ReadWriteMany"])),
            ("/metadata/name", json!("task-df-2")),
            ("/metadata/name", json!("")),
            ("/metadata/labels", json!({})),
            ("/metadata/labels", json!("bad")),
            ("/metadata/labels/dark-factory.io~1instance", json!("other")),
            ("/metadata/labels/dark-factory.io~1task-key", json!("DF-2")),
            (
                "/metadata/labels/app.kubernetes.io~1managed-by",
                json!("other"),
            ),
            ("/metadata", json!(null)),
            ("/spec", json!(null)),
        ] {
            let body = claim_request("CREATE", claim_with(pointer, value), Value::Null);
            for mutate in [true, false] {
                assert!(!allowed(&harness, &body, mutate).await, "{pointer}");
            }
        }
        let mut body = claim_request("CREATE", fixtures().1, Value::Null);
        body["request"]["namespace"] = json!("other");
        assert_eq!(
            message(&harness, &body, false).await,
            "unexpected workspace admission target"
        );
    }

    #[tokio::test]
    async fn an_incompatible_or_relabelled_claim_is_never_adopted() {
        let harness = harness();
        let (_, safe) = fixtures();
        let unprotected = json!({"metadata": {"name": "scratch"}, "spec": {}});
        for (old, new) in [
            (
                claim_with("/spec/accessModes", json!(["ReadWriteOnce"])),
                safe.clone(),
            ),
            (
                claim_with("/spec/storageClassName", json!("other-storage")),
                safe.clone(),
            ),
            (claim_with("/metadata/labels", json!({})), safe.clone()),
            (safe.clone(), claim_with("/metadata/labels", json!({}))),
            (
                claim_with("/metadata/labels/dark-factory.io~1task-key", json!("DF-2")),
                safe.clone(),
            ),
            (unprotected.clone(), safe.clone()),
            (safe.clone(), unprotected),
            (Value::Null, safe),
        ] {
            let body = claim_request("UPDATE", new, old);
            for mutate in [true, false] {
                assert!(!allowed(&harness, &body, mutate).await, "{body}");
            }
        }
    }

    #[tokio::test]
    async fn unrelated_claims_are_left_alone() {
        let harness = harness();
        let claim = json!({"metadata": {"name": "scratch"},
                           "spec": {"accessModes": ["ReadWriteMany"], "storageClassName": "x"}});
        for old in [Value::Null, claim.clone()] {
            let operation = if old.is_null() { "CREATE" } else { "UPDATE" };
            let body = claim_request(operation, claim.clone(), old);
            assert_eq!(patch(&harness, &body).await, Value::Null);
            assert!(allowed(&harness, &body, false).await);
        }
        assert!(
            allowed(
                &harness,
                &claim_request("DELETE", Value::Null, claim),
                false
            )
            .await
        );
        assert_eq!(api_calls(&harness), 0);
    }

    #[tokio::test]
    async fn only_the_authorized_actor_deletes_an_unused_compatible_claim() {
        let harness = harness();
        harness.kube.set(PODS, json!({"items": []}));
        let delete = |claim: Value| claim_request("DELETE", Value::Null, claim);
        let (pod, claim) = fixtures();
        assert!(allowed(&harness, &delete(claim.clone()), false).await);
        assert_eq!(api_calls(&harness), 1);
        let mut other_user = delete(claim.clone());
        other_user["request"]["userInfo"]["username"] = json!("other");
        let mut bad = vec![other_user, delete(Value::Null)];
        for (pointer, value) in [
            ("/metadata/uid", json!("")),
            ("/metadata/labels/dark-factory.io~1instance", json!("other")),
            ("/metadata/labels/dark-factory.io~1task-key", json!("DF-2")),
            ("/metadata/labels", json!({})),
            ("/spec/storageClassName", json!("other-storage")),
            ("/spec/accessModes", json!(["ReadWriteOnce"])),
        ] {
            bad.push(delete(claim_with(pointer, value)));
        }
        bad.push(delete(json!({"metadata": {"name": "other", "labels": {
            "dark-factory.io/instance": "factory"}}, "spec": {}})));
        for body in bad {
            assert!(!allowed(&harness, &body, false).await, "{body}");
        }
        assert!(!allowed(&harness, &delete(claim.clone()), true).await);
        assert_eq!(api_calls(&harness), 1);
        harness.kube.set_pod(&pod);
        assert_eq!(
            message(&harness, &delete(claim.clone()), false).await,
            "workspace is in use or deletion checks are unavailable"
        );
        harness.kube.fail(PODS, ApiError::Other("down".to_string()));
        assert_eq!(
            message(&harness, &delete(claim.clone()), false).await,
            UNDECIDED
        );
        // Without a configured actor nobody may delete, not even "".
        let harness = harness_with(AdmissionSettings {
            delete_actor: String::new(),
            ..settings()
        });
        let body = request("persistentvolumeclaims", "DELETE", Value::Null, claim, "");
        assert!(!allowed(&harness, &body, false).await);
    }

    // --- bindings and the release ---

    fn binding(uid: &str) -> Value {
        let object = json!({"metadata": {"name": "run-df-1-1", "uid": uid},
                            "target": {"kind": "Node", "name": "k8s-gpu"}});
        let mut body = pod_request("CREATE", object, Value::Null, "scheduler");
        body["request"]["subResource"] = json!("binding");
        body["request"]["name"] = json!("run-df-1-1");
        body
    }

    #[tokio::test]
    async fn malformed_bindings_are_denied_without_a_lookup() {
        let harness = harness();
        for (pointer, value, expected) in [
            (
                "/target/name",
                json!("other"),
                "binding must target a designated sandbox worker",
            ),
            // The name in our configuration is not the Kubernetes name.
            (
                "/target/name",
                json!("gpu"),
                "binding must target a designated sandbox worker",
            ),
            (
                "/target/kind",
                json!("Pod"),
                "binding must target a designated sandbox worker",
            ),
            (
                "/metadata/name",
                json!("x"),
                "binding pod name is missing or inconsistent",
            ),
            ("/metadata/uid", json!(""), "binding pod UID is required"),
            ("/metadata", json!(null), "invalid binding metadata"),
        ] {
            let mut body = binding("pod-uid");
            *body["request"]["object"].pointer_mut(pointer).unwrap() = value;
            assert_eq!(message(&harness, &body, false).await, expected);
        }
        for key in [
            "dark-factory.io/task-key",
            "dark-factory.io/instance",
            "app.kubernetes.io/managed-by",
        ] {
            let mut body = binding("pod-uid");
            body["request"]["object"]["metadata"]["labels"] = json!({key: "changed"});
            assert_eq!(
                message(&harness, &body, false).await,
                "binding cannot change workspace identity labels"
            );
        }
        let mut legacy = binding("pod-uid");
        legacy["request"]["resource"]["resource"] = json!("bindings");
        legacy["request"]["subResource"] = json!("");
        assert_eq!(
            message(&harness, &legacy, false).await,
            "legacy binding is not permitted"
        );
        legacy["request"]["subResource"] = json!("binding");
        assert_eq!(
            message(&harness, &legacy, false).await,
            "unexpected binding request"
        );
        assert!(!allowed(&harness, &binding("pod-uid"), true).await);
        assert_eq!(api_calls(&harness), 0);
    }

    #[tokio::test]
    async fn release_and_binding_follow_the_durable_reservation() {
        let harness = harness();
        let (pod, _) = fixtures();
        let release = |user: &str| pod_request("UPDATE", released(&pod), pod.clone(), user);
        assert!(!allowed(&harness, &release(CONTROLLER), false).await);
        let gates = || harness.gate.release_gates(3, "coordinator", "anchor");
        gates().await.unwrap();
        let writes = *harness.store.writes.lock().unwrap();
        assert!(!allowed(&harness, &release("other"), false).await);
        assert!(allowed(&harness, &release(CONTROLLER), false).await);
        assert_eq!(
            message(&harness, &binding("pod-uid"), false).await,
            "desktop scheduling gate is still present"
        );
        harness.kube.set_pod(&released(&pod));
        assert!(allowed(&harness, &binding("pod-uid"), false).await);
        assert_eq!(*harness.store.writes.lock().unwrap(), writes);

        // The API is down: both reviews are denied.
        harness
            .kube
            .fail(CLAIM, ApiError::Other("down".to_string()));
        for body in [release(CONTROLLER), binding("pod-uid")] {
            assert_eq!(message(&harness, &body, false).await, UNDECIDED);
        }
        harness.kube.set(CLAIM, fixtures().1);

        // A delayed binding for the old uid is denied after the handoff.
        let mut next = pod.clone();
        next["metadata"]["uid"] = json!("replacement-pod");
        harness.kube.set_pod(&next);
        gates().await.unwrap();
        harness.kube.set_pod(&released(&next));
        assert!(!allowed(&harness, &binding("pod-uid"), false).await);
        assert!(allowed(&harness, &binding("replacement-pod"), false).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_api_denies_before_the_webhook_times_out() {
        let harness = harness();
        let (pod, claim) = fixtures();
        let gates = harness.gate.release_gates(3, "coordinator", "anchor");
        gates.await.unwrap();
        harness.kube.set_pod(&released(&pod));
        // Every single call is fast enough, all of them together are not.
        *harness.kube.get_delay.lock().unwrap() = Duration::from_secs(2);
        let start = tokio::time::Instant::now();
        assert_eq!(
            message(&harness, &binding("pod-uid"), false).await,
            UNDECIDED
        );
        assert_eq!(start.elapsed(), REVIEW_TIMEOUT);

        *harness.kube.get_delay.lock().unwrap() = Duration::from_secs(4);
        let release = pod_request("UPDATE", released(&pod), pod.clone(), CONTROLLER);
        let delete = request(
            "persistentvolumeclaims",
            "DELETE",
            Value::Null,
            claim,
            DELETE_ACTOR,
        );
        for body in [release, delete] {
            assert_eq!(message(&harness, &body, false).await, UNDECIDED);
        }
    }

    // --- HTTPS ---

    fn client(cert: &str, port: u16) -> reqwest::Client {
        let path = format!("{}/testdata/{cert}", env!("CARGO_MANIFEST_DIR"));
        let cert = reqwest::Certificate::from_pem(&std::fs::read(path).unwrap()).unwrap();
        reqwest::Client::builder()
            .tls_certs_only([cert])
            .no_proxy()
            .resolve("localhost", ([127, 0, 0, 1], port).into())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_sending_is_cut_off() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (sent, limit, answer) in [
            ("", HEADER_TIMEOUT, ""),
            ("POST /validate HTTP/1.1\r\nX: ", HEADER_TIMEOUT, ""),
            (
                "POST /validate HTTP/1.1\r\nHost: x\r\nContent-Length: 9\r\n\r\n{",
                REQUEST_TIMEOUT,
                "HTTP/1.1 408",
            ),
        ] {
            let (mut client, server) = tokio::io::duplex(1024);
            let connection = tokio::spawn(serve_connection(server, router(harness().gate)));
            client.write_all(sent.as_bytes()).await.unwrap();
            let start = tokio::time::Instant::now();
            let mut received = String::new();
            client.read_to_string(&mut received).await.unwrap();
            connection.await.unwrap();
            assert!(received.starts_with(answer), "{sent:?}: {received:?}");
            // The timer wheel may be a few milliseconds late.
            assert!(start.elapsed() >= limit && start.elapsed() < limit + Duration::from_secs(1));
        }
    }

    #[tokio::test]
    async fn https_serves_reviews_and_reloads_the_certificate() {
        let dir = std::env::temp_dir().join(format!("wol-proxy-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let install = |name: &str| {
            for kind in ["crt", "key"] {
                let source = format!("{}/testdata/{name}.{kind}", env!("CARGO_MANIFEST_DIR"));
                std::fs::copy(source, dir.join(kind)).unwrap();
            }
        };
        install("test-only-a");
        let path = |kind: &str| dir.join(kind).to_str().unwrap().to_string();
        let harness = harness_with(AdmissionSettings {
            cert_path: path("crt"),
            key_path: path("key"),
            ..settings()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_on(
            listener,
            Arc::clone(&harness.gate),
            Duration::from_millis(20),
        ));
        let url = format!("https://localhost:{port}");
        let body = pod_request("CREATE", json!({"spec": {}}), Value::Null, "x");
        let post = |client: reqwest::Client, path: &str, body: String| {
            client.post(format!("{url}{path}")).body(body).send()
        };

        let old = client("test-only-a.crt", port);
        let response = post(old.clone(), "/mutate", body.to_string())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let review: Value = response.json().await.unwrap();
        assert_eq!(review["response"]["patchType"], "JSONPatch");
        let response = post(old.clone(), "/validate", body.to_string())
            .await
            .unwrap();
        let review: Value = response.json().await.unwrap();
        assert_eq!(review["response"]["allowed"], false);
        let large = " ".repeat(MAX_BODY + 1);
        // The server may close the connection before the client sent it all.
        if let Ok(response) = post(old, "/mutate", large).await {
            assert_eq!(response.status(), 413);
        }

        // A broken file keeps the previous certificate.
        std::fs::write(dir.join("crt"), "broken").unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let fresh = client("test-only-a.crt", port);
        assert!(post(fresh, "/mutate", body.to_string()).await.is_ok());

        install("test-only-b");
        let mut reloaded = false;
        for _ in 0..100 {
            let fresh = client("test-only-b.crt", port);
            if post(fresh, "/mutate", body.to_string()).await.is_ok() {
                reloaded = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(reloaded);
        server.abort();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
