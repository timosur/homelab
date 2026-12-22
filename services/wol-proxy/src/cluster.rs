//! Read-only Kubernetes checks for the sleep coordination: is a node Ready,
//! does its kubelet still renew its Lease, and do pods need it awake.

use std::future::Future;
use std::time::Duration;

use futures_util::future::BoxFuture;
use k8s_openapi::api::coordination::v1::Lease;
use k8s_openapi::api::core::v1::{Node, Pod};
use kube::api::ListParams;
use serde::Deserialize;

const API_TIMEOUT: Duration = Duration::from_secs(5);

pub trait NodeObserver: Send + Sync + 'static {
    /// Whether the node's `Ready` condition is `True`.
    fn node_ready(&self, kubernetes_node: &str) -> BoxFuture<'static, Result<bool, String>>;
    /// The `renewTime` of the node's kubelet Lease, only to compare for change.
    fn lease_revision(&self, kubernetes_node: &str) -> BoxFuture<'static, Result<String, String>>;
}

pub trait DemandSource: Send + Sync + 'static {
    /// `Ok(true)`: something needs `node` awake. `Err`: unknown (never suspend).
    fn demand(&self, node: &str) -> BoxFuture<'static, Result<bool, String>>;
}

async fn bounded<T>(
    what: &str,
    call: impl Future<Output = Result<T, kube::Error>>,
) -> Result<T, String> {
    tokio::time::timeout(API_TIMEOUT, call)
        .await
        .map_err(|_| format!("{what}: the Kubernetes API timed out"))?
        .map_err(|err| format!("{what}: {err}"))
}

/// The production [`NodeObserver`].
pub struct KubeCluster {
    client: kube::Client,
}

impl KubeCluster {
    pub fn new(client: kube::Client) -> KubeCluster {
        KubeCluster { client }
    }
}

impl NodeObserver for KubeCluster {
    fn node_ready(&self, kubernetes_node: &str) -> BoxFuture<'static, Result<bool, String>> {
        let api: kube::Api<Node> = kube::Api::all(self.client.clone());
        let name = kubernetes_node.to_string();
        Box::pin(async move {
            let node = bounded(&format!("node {name}"), api.get(&name)).await?;
            Ok(node
                .status
                .and_then(|status| status.conditions)
                .unwrap_or_default()
                .iter()
                .any(|condition| condition.type_ == "Ready" && condition.status == "True"))
        })
    }

    fn lease_revision(&self, kubernetes_node: &str) -> BoxFuture<'static, Result<String, String>> {
        let api: kube::Api<Lease> = kube::Api::namespaced(self.client.clone(), "kube-node-lease");
        let name = kubernetes_node.to_string();
        Box::pin(async move {
            bounded(&format!("node lease {name}"), api.get(&name))
                .await?
                .spec
                .and_then(|spec| spec.renew_time)
                .map(|renewal| renewal.0.to_string())
                .ok_or_else(|| format!("node lease {name}: no renewTime"))
        })
    }
}

/// Pods in `namespace` that need `node` awake.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PodRule {
    pub node: String,
    pub namespace: String,
    #[serde(default)]
    pub label_selector: Option<String>,
    /// Count Succeeded and Failed pods too: a finished sandbox pod still
    /// holds its workspace until Kubernetes removes it.
    #[serde(default)]
    pub include_finished: bool,
}

/// The [`DemandSource`] that lists the pods of every rule for the node.
pub struct PodDemand {
    client: kube::Client,
    rules: Vec<PodRule>,
}

impl PodDemand {
    pub fn new(client: kube::Client, rules: Vec<PodRule>) -> PodDemand {
        PodDemand { client, rules }
    }
}

async fn any_pod(client: kube::Client, rule: &PodRule) -> Result<bool, String> {
    let api: kube::Api<Pod> = kube::Api::namespaced(client, &rule.namespace);
    let mut params = ListParams::default();
    if let Some(selector) = &rule.label_selector {
        params = params.labels(selector);
    }
    if !rule.include_finished {
        params = params.fields("status.phase!=Succeeded,status.phase!=Failed");
    }
    let what = format!("pods in {}", rule.namespace);
    let pods = bounded(&what, api.list(&params)).await?;
    if pods
        .metadata
        .continue_
        .is_some_and(|token| !token.is_empty())
    {
        return Err(format!("{what}: incomplete list"));
    }
    Ok(!pods.items.is_empty())
}

impl DemandSource for PodDemand {
    fn demand(&self, node: &str) -> BoxFuture<'static, Result<bool, String>> {
        let client = self.client.clone();
        let mut rules = self.rules.clone();
        rules.retain(|rule| rule.node == node);
        Box::pin(async move {
            let mut unknown = None;
            for rule in &rules {
                match any_pod(client.clone(), rule).await {
                    Ok(true) => return Ok(true),
                    Ok(false) => {}
                    // A later rule can still prove the demand.
                    Err(err) => unknown = Some(err),
                }
            }
            unknown.map_or(Ok(false), Err)
        })
    }
}

#[cfg(test)]
mod tests {
    // Ports the any_workload and node_lease_revision behaviors of
    // tests/test_sandboxes.py against a local HTTP server.
    use super::*;
    use axum::http::{StatusCode, Uri};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    type Requests = Arc<Mutex<Vec<String>>>;

    /// A client for a fake API server that answers by request path (404
    /// otherwise) and records every request.
    async fn api(responses: Vec<(&'static str, Value)>) -> (kube::Client, Requests) {
        let requests = Requests::default();
        let seen = Arc::clone(&requests);
        let app = axum::Router::new().fallback(move |uri: Uri| async move {
            seen.lock().unwrap().push(uri.to_string());
            match responses.iter().find(|(path, _)| *path == uri.path()) {
                Some((_, body)) => (StatusCode::OK, axum::Json(body.clone())),
                None => (StatusCode::NOT_FOUND, axum::Json(json!({}))),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (client(&url), requests)
    }

    fn client(url: &str) -> kube::Client {
        kube::Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap()
    }

    fn pods(count: usize) -> Value {
        json!({"metadata": {}, "items": vec![json!({"metadata": {"name": "p"}}); count]})
    }

    fn rule(namespace: &str) -> PodRule {
        PodRule {
            node: "desktop".to_string(),
            namespace: namespace.to_string(),
            label_selector: None,
            include_finished: false,
        }
    }

    const BUILDS: &str = "/api/v1/namespaces/builds/pods";
    const SANDBOXES: &str = "/api/v1/namespaces/sandboxes/pods";

    #[tokio::test]
    async fn node_ready_reads_the_ready_condition() {
        let node =
            |conditions: Value| json!({"metadata": {}, "status": {"conditions": conditions}});
        let (client, _) = api(vec![
            (
                "/api/v1/nodes/up",
                node(json!([
                    {"type": "MemoryPressure", "status": "False"},
                    {"type": "Ready", "status": "True"},
                ])),
            ),
            (
                "/api/v1/nodes/down",
                node(json!([
                    {"type": "MemoryPressure", "status": "True"},
                    {"type": "Ready", "status": "Unknown"},
                ])),
            ),
            ("/api/v1/nodes/new", json!({"metadata": {}})),
        ])
        .await;
        let cluster = KubeCluster::new(client);
        assert_eq!(cluster.node_ready("up").await, Ok(true));
        assert_eq!(cluster.node_ready("down").await, Ok(false));
        assert_eq!(cluster.node_ready("new").await, Ok(false));
        assert!(cluster.node_ready("missing").await.is_err());
    }

    #[tokio::test]
    async fn lease_revision_is_the_renew_time() {
        const LEASES: &str = "/apis/coordination.k8s.io/v1/namespaces/kube-node-lease/leases";
        let path = |name: &str| -> &'static str { format!("{LEASES}/{name}").leak() };
        let lease = |spec: Value| json!({"metadata": {}, "spec": spec});
        let (client, _) = api(vec![
            (
                path("up"),
                lease(json!({"renewTime": "2026-01-02T03:04:05.123456Z"})),
            ),
            (path("never"), lease(json!({}))),
        ])
        .await;
        let cluster = KubeCluster::new(client);
        assert_eq!(
            cluster.lease_revision("up").await.as_deref(),
            Ok("2026-01-02T03:04:05.123456Z")
        );
        assert!(cluster.lease_revision("never").await.is_err());
        assert!(cluster.lease_revision("missing").await.is_err());
    }

    #[tokio::test]
    async fn finished_pods_are_excluded_unless_the_rule_includes_them() {
        let (client, requests) = api(vec![(BUILDS, pods(0)), (SANDBOXES, pods(1))]).await;
        let sandboxes = PodRule {
            include_finished: true,
            ..rule("sandboxes")
        };
        let demand = PodDemand::new(client, vec![rule("builds"), sandboxes]);
        assert_eq!(demand.demand("desktop").await, Ok(true));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let query = |index: usize| -> Vec<(String, String)> {
            url::Url::parse(&format!("http://x{}", requests[index]))
                .unwrap()
                .query_pairs()
                .into_owned()
                .collect()
        };
        assert!(query(0).contains(&(
            "fieldSelector".to_string(),
            "status.phase!=Succeeded,status.phase!=Failed".to_string()
        )));
        assert!(!query(1).iter().any(|(key, _)| key == "fieldSelector"));
    }

    #[tokio::test]
    async fn the_label_selector_is_sent_and_other_nodes_are_not_listed() {
        let (client, requests) = api(vec![(BUILDS, pods(0))]).await;
        let labelled = PodRule {
            label_selector: Some("app=build".to_string()),
            ..rule("builds")
        };
        let demand = PodDemand::new(client, vec![labelled]);
        assert_eq!(demand.demand("other").await, Ok(false));
        assert!(requests.lock().unwrap().is_empty());
        assert_eq!(demand.demand("desktop").await, Ok(false));
        assert!(requests.lock().unwrap()[0].contains("labelSelector=app%3Dbuild"));
    }

    #[tokio::test]
    async fn an_incomplete_or_failed_list_is_unknown_but_never_hides_demand() {
        let incomplete = json!({"metadata": {"continue": "token"}, "items": []});
        let (client, _) = api(vec![(BUILDS, incomplete), (SANDBOXES, pods(1))]).await;
        let demand = |rules| PodDemand::new(client.clone(), rules);
        let err = demand(vec![rule("builds")]).demand("desktop").await;
        assert!(err.unwrap_err().contains("incomplete"));
        let missing = demand(vec![rule("missing")]).demand("desktop").await;
        assert!(missing.is_err());
        let both = demand(vec![rule("builds"), rule("sandboxes")]);
        assert_eq!(both.demand("desktop").await, Ok(true));
    }

    #[tokio::test]
    async fn a_hanging_api_times_out() {
        // Accepts connections in the backlog and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = client(&format!("http://{}", listener.local_addr().unwrap()));
        let cluster = KubeCluster::new(client.clone());
        let demand = PodDemand::new(client, vec![rule("builds")]);
        let (ready, lease, demand) = tokio::join!(
            cluster.node_ready("up"),
            cluster.lease_revision("up"),
            demand.demand("desktop")
        );
        assert!(ready.unwrap_err().contains("timed out"));
        assert!(lease.unwrap_err().contains("timed out"));
        assert!(demand.unwrap_err().contains("timed out"));
    }

    #[test]
    fn pod_rule_config_names_and_defaults() {
        let parsed: PodRule = serde_yaml::from_str("{node: desktop, namespace: builds}").unwrap();
        assert_eq!(parsed, rule("builds"));
        let parsed: PodRule = serde_yaml::from_str(
            "{node: desktop, namespace: s, labelSelector: a=b, includeFinished: true}",
        )
        .unwrap();
        assert!(parsed.include_finished);
        assert_eq!(parsed.label_selector.as_deref(), Some("a=b"));
    }
}
