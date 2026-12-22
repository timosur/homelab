//! Readiness checks: TCP probe and Kubernetes Node `Ready` condition.

use std::time::Duration;

use crate::config::NodeConfig;

/// Probe a `host:port` TCP target.
pub async fn tcp_probe(target: &str, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, tokio::net::TcpStream::connect(target)).await,
        Ok(Ok(_stream))
    )
}

/// True when every configured readiness check passes. With no `ready` section
/// the node counts as ready as soon as the wake packet was sent.
pub async fn node_ready(config: &NodeConfig) -> bool {
    let Some(ready) = &config.ready else {
        return true;
    };
    let timeout = Duration::from_secs(config.ready_poll_seconds.max(1));
    if let Some(tcp) = &ready.tcp {
        if !tcp_probe(tcp, timeout).await {
            return false;
        }
    }
    if ready.kubernetes_node_ready == Some(true) {
        let node_name = config.kubernetes_node.as_deref().unwrap_or("");
        if !kubernetes_node_ready(node_name).await {
            return false;
        }
    }
    true
}

/// Query the Kubernetes API for the Node's `Ready` condition. Uses the
/// in-cluster service account when available; fails closed (false) when the
/// API cannot be reached or the condition is not `True`.
async fn kubernetes_node_ready(node_name: &str) -> bool {
    let Some(api) = kubernetes_api() else {
        tracing::debug!("no in-cluster Kubernetes API; cannot check node Ready");
        return false;
    };
    api.node_ready(node_name).await
}

/// The Kubernetes client, built once per process from the service account.
struct KubernetesClient {
    base: String,
    token_path: String,
    client: reqwest::Client,
}

impl KubernetesClient {
    async fn node_ready(&self, node_name: &str) -> bool {
        // Service account tokens rotate: read the mounted file on every check.
        let Ok(token) = std::fs::read_to_string(&self.token_path) else {
            return false;
        };
        let url = format!("{}/api/v1/nodes/{node_name}", self.base);
        let Ok(response) = self.client.get(&url).bearer_auth(token.trim()).send().await else {
            return false;
        };
        if !response.status().is_success() {
            return false;
        }
        let Ok(body) = response.text().await else {
            return false;
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) else {
            return false;
        };
        parsed
            .get("status")
            .and_then(|status| status.get("conditions"))
            .and_then(|conditions| conditions.as_array())
            .map(|conditions| {
                conditions.iter().any(|condition| {
                    condition.get("type").and_then(|t| t.as_str()) == Some("Ready")
                        && condition.get("status").and_then(|s| s.as_str()) == Some("True")
                })
            })
            .unwrap_or(false)
    }
}

struct InClusterApi {
    base: String,
    token_path: String,
    ca_cert: Option<String>,
}

fn kubernetes_api() -> Option<&'static KubernetesClient> {
    static CLIENT: std::sync::OnceLock<Option<KubernetesClient>> = std::sync::OnceLock::new();
    CLIENT.get_or_init(build_kubernetes_client).as_ref()
}

fn build_kubernetes_client() -> Option<KubernetesClient> {
    let api = in_cluster_api()?;
    let mut builder = reqwest::Client::builder()
        // The Kubernetes API server is a cluster-internal address; a proxy
        // advertised in the environment must never intercept it.
        .no_proxy()
        .timeout(Duration::from_secs(5));
    if let Some(ca) = &api.ca_cert {
        match reqwest::Certificate::from_pem(ca.as_bytes()) {
            Ok(cert) => {
                // Trust the in-cluster CA and nothing else: the API server
                // certificate is signed by it. This is the reqwest 0.13
                // replacement for `add_root_certificate` combined with
                // `tls_built_in_root_certs(false)` (reqwest 0.13 dropped the
                // latter and deprecated the former).
                builder = builder.tls_certs_only([cert]);
            }
            Err(err) => {
                tracing::warn!("cannot parse Kubernetes CA certificate: {err}");
                return None;
            }
        }
    }
    let client = builder.build().ok()?;
    Some(KubernetesClient {
        base: api.base,
        token_path: api.token_path,
        client,
    })
}

fn in_cluster_api() -> Option<InClusterApi> {
    let host = std::env::var("KUBERNETES_SERVICE_HOST").ok()?;
    let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".to_string());
    let token_path = "/var/run/secrets/kubernetes.io/serviceaccount/token";
    let ca_path = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt";
    let ca_cert = std::fs::read_to_string(ca_path).ok();
    Some(InClusterApi {
        base: format!("https://{host}:{port}"),
        token_path: token_path.to_string(),
        ca_cert,
    })
}

#[cfg(test)]
mod tests {
    // Ports the TCP health probe of Backend.check_health (wol_proxy/proxy.py:
    // asyncio.open_connection with a timeout, False on any error); the Python
    // suite exercised the probe through the wake-and-wait flow in
    // tests/test_sandboxes.py (e.g. test_pending_sandbox_wakes_unready_node).
    use super::*;

    #[tokio::test]
    async fn tcp_probe_succeeds_for_a_listening_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let _guard = listener.accept().await;
        });
        assert!(tcp_probe(&addr.to_string(), Duration::from_secs(1)).await);
        drop(accept);
    }

    #[tokio::test]
    async fn rotated_service_account_token_is_picked_up() {
        // A fake API server that only accepts the token issued last.
        let app = axum::Router::new().fallback(|headers: axum::http::HeaderMap| async move {
            let ready = headers["authorization"] == "Bearer second";
            let status = if ready { "True" } else { "False" };
            axum::Json(serde_json::json!({
                "status": {"conditions": [{"type": "Ready", "status": status}]}
            }))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let token_path =
            std::env::temp_dir().join(format!("wol-proxy-token-{}", std::process::id()));
        let api = KubernetesClient {
            base,
            token_path: token_path.to_str().unwrap().to_string(),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        std::fs::write(&token_path, "first\n").unwrap();
        assert!(!api.node_ready("desktop").await);
        std::fs::write(&token_path, "second\n").unwrap();
        assert!(api.node_ready("desktop").await);
        std::fs::remove_file(&token_path).unwrap();
        assert!(!api.node_ready("desktop").await, "fails closed");
    }

    #[tokio::test]
    async fn tcp_probe_fails_for_a_closed_port() {
        // Port 1 on localhost is not served in test environments.
        assert!(!tcp_probe("127.0.0.1:1", Duration::from_millis(300)).await);
    }

    #[tokio::test]
    async fn node_without_ready_section_is_immediately_ready() {
        let config = crate::config::NodeConfig {
            name: "desktop".to_string(),
            mac: "02:00:00:00:00:01".to_string(),
            broadcast: None,
            kubernetes_node: None,
            wake: vec![],
            ready: None,
            wake_timeout_seconds: 1,
            ready_poll_seconds: 1,
            sleep: None,
        };
        assert!(node_ready(&config).await);
    }

    #[tokio::test]
    async fn tcp_readiness_reflects_the_probe() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = crate::config::NodeConfig {
            name: "desktop".to_string(),
            mac: "02:00:00:00:00:01".to_string(),
            broadcast: None,
            kubernetes_node: None,
            wake: vec![],
            ready: Some(crate::config::ReadyConfig {
                tcp: Some(addr.to_string()),
                kubernetes_node_ready: None,
            }),
            wake_timeout_seconds: 1,
            ready_poll_seconds: 1,
            sleep: None,
        };
        assert!(node_ready(&config).await);

        let closed = crate::config::NodeConfig {
            ready: Some(crate::config::ReadyConfig {
                tcp: Some("127.0.0.1:1".to_string()),
                kubernetes_node_ready: None,
            }),
            ..config
        };
        assert!(!node_ready(&closed).await);
    }
}
