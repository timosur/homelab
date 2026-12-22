//! Admin HTTP server: `/healthz`, `/readyz`, `/metrics`.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use serde_json::json;

use crate::config::parse_listen_addr;

/// Endpoints on the admin port. `/healthz` is liveness: 200 while the process
/// runs. `/readyz` is readiness: 200 once the server is up and serving (the
/// whole job of this service is to wake nodes that are *not* up, so node
/// state must not gate readiness; node phases are reported via `/metrics`).
/// `/metrics` exposes the Prometheus registry.
///
/// The server runs until its task is cancelled: the process keeps the admin
/// endpoints up while the TCP listeners drain their sessions, and the caller
/// aborts the task once the drain ends.
pub async fn serve(admin_listen: &str) -> Result<(), String> {
    let listen =
        parse_listen_addr(admin_listen, "admin listen").map_err(|err| format!("admin: {err}"))?;

    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics));

    let addr = format!("{}:{}", listen.host, listen.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|err| format!("cannot bind admin {addr}: {err}"))?;
    tracing::info!(addr = %addr, "admin server listening");

    axum::serve(listener, app)
        .await
        .map_err(|err| format!("admin server error: {err}"))
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

async fn readyz() -> impl IntoResponse {
    (StatusCode::OK, axum::Json(json!({"status": "ready"})))
}

/// The metrics endpoint renders the Open Metrics text exposition. The classic
/// Prometheus content type keeps every scrape configuration working; the
/// Open Metrics `# EOF` marker is inert for plain-text scrapers.
const METRICS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

async fn metrics() -> impl IntoResponse {
    match crate::metrics::render() {
        Ok(body) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, METRICS_CONTENT_TYPE)],
            body,
        ),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(axum::http::header::CONTENT_TYPE, METRICS_CONTENT_TYPE)],
            format!("metrics error: {err}"),
        ),
    }
}

pub(crate) async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received");
}

#[cfg(test)]
mod tests {
    // Ports the admin-endpoint expectations of the Rust service contract
    // (the Python service had no health endpoints; these are new in the Rust
    // rewrite per the approved design: /healthz, /readyz, /metrics).
    use super::*;

    #[tokio::test]
    async fn admin_endpoints_answer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/healthz", get(healthz))
            .route("/readyz", get(readyz))
            .route("/metrics", get(metrics));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let health = client
            .get(format!("http://{addr}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);

        let ready = client
            .get(format!("http://{addr}/readyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(ready.status(), StatusCode::OK);
        let body: serde_json::Value = ready.json().await.unwrap();
        assert_eq!(body["status"], json!("ready"));

        let metrics = client
            .get(format!("http://{addr}/metrics"))
            .send()
            .await
            .unwrap();
        assert_eq!(metrics.status(), StatusCode::OK);
    }

    #[test]
    fn parse_listen_addr_rejects_port_zero() {
        assert!(parse_listen_addr("0.0.0.0:0", "admin").is_err());
    }
}
