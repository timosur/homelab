//! `wol-proxy agent`: hostNetwork relay that sends the WoL magic packet.
//!
//! The agent runs on an always-on node and serves `POST /v1/wake` with a
//! bearer token. The request carries the target MAC and an optional broadcast
//! address; the agent sends the UDP packet from its own network position.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::{parse_listen_addr, AgentConfig};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WakeRequest {
    /// Target MAC, `aa:bb:cc:dd:ee:ff` form.
    mac: String,
    /// Directed broadcast address; defaults to the agent's configured one.
    #[serde(default)]
    broadcast: Option<String>,
}

#[derive(Debug, Serialize)]
struct WakeResponse {
    status: &'static str,
}

struct Agent {
    token: String,
    default_broadcast: Option<String>,
}

/// Run the agent server until shutdown.
pub async fn serve(config: &AgentConfig) -> Result<(), String> {
    let listen = parse_listen_addr(&config.listen, "agent listen")
        .map_err(|err| format!("agent: {err}"))?;
    let token = config
        .token
        .clone()
        .or_else(|| {
            config
                .token_file
                .as_ref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .map(|token| token.trim().to_string())
        })
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            "agent: a bearer token is required (token or tokenFile)".to_string()
        })?;

    let state = Arc::new(Agent {
        token,
        default_broadcast: config.default_broadcast.clone(),
    });

    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/wake", post(wake))
        .with_state(state);

    let addr = format!("{}:{}", listen.host, listen.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|err| format!("cannot bind agent {addr}: {err}"))?;
    tracing::info!(addr = %addr, "agent server listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(crate::admin::shutdown_signal())
        .await
        .map_err(|err| format!("agent server error: {err}"))
}

async fn healthz() -> StatusCode {
    StatusCode::OK
}

async fn wake(
    State(agent): State<Arc<Agent>>,
    headers: HeaderMap,
    Json(request): Json<WakeRequest>,
) -> Result<Json<WakeResponse>, (StatusCode, Json<serde_json::Value>)> {
    if !authorized(&headers, &agent.token) {
        tracing::warn!("agent rejected an unauthenticated wake request");
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "missing or invalid bearer token"})),
        ));
    }
    let mac = crate::config::parse_mac(&request.mac)
        .ok_or_else(|| bad_request("mac must be six hex bytes"))?;
    let broadcast = match &request.broadcast {
        Some(value) => value
            .parse::<std::net::Ipv4Addr>()
            .map_err(|_| bad_request("broadcast must be an IPv4 address"))?,
        None => agent
            .default_broadcast
            .as_deref()
            .and_then(|value| value.parse().ok())
            .unwrap_or(std::net::Ipv4Addr::new(255, 255, 255, 255)),
    };
    crate::wol::send_magic_packet(&mac, broadcast, 9)
        .await
        .map_err(|err| {
            tracing::error!("agent could not send magic packet: {err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "could not send the magic packet"})),
            )
        })?;
    tracing::info!(mac = %crate::config::format_mac(&mac), "agent sent magic packet");
    Ok(Json(WakeResponse { status: "sent" }))
}

fn bad_request(message: &str) -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({"error": message})))
}

/// Bearer-token check with constant-time comparison.
fn authorized(headers: &HeaderMap, token: &str) -> bool {
    let Some(provided) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    else {
        return false;
    };
    // Equal lengths are required for the compare; the helper already
    // short-circuits on length, so pad nothing here.
    constant_time_eq::constant_time_eq(provided.as_bytes(), token.as_bytes())
}

#[cfg(test)]
mod tests {
    // The Python service had no agent endpoint (wol_proxy/server.py only
    // exposed the wake proxy); the `wol-agent` HTTP relay with bearer auth is
    // new in the Rust rewrite per the approved design. These tests assert the
    // contract: bearer required, constant-time compare, strict request
    // validation, and a successful send.
    use super::*;

    #[test]
    fn constant_time_eq_matches_plain_equality() {
        assert!(constant_time_eq::constant_time_eq(b"token", b"token"));
        assert!(!constant_time_eq::constant_time_eq(b"token", b"Token"));
        assert!(!constant_time_eq::constant_time_eq(b"token", b"tokens"));
        assert!(!constant_time_eq::constant_time_eq(b"", b"x"));
    }

    #[test]
    fn bearer_header_is_required() {
        let mut headers = HeaderMap::new();
        assert!(!authorized(&headers, "t"));
        headers.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_str("Basic dXNlcjpwYXNz").unwrap(),
        );
        assert!(!authorized(&headers, "t"));
        headers.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_str("Bearer t").unwrap(),
        );
        assert!(authorized(&headers, "t"));
        assert!(!authorized(&headers, "other"));
    }

    #[tokio::test]
    async fn agent_serves_healthz_and_rejects_unauthenticated_wake() {
        let state = Arc::new(Agent {
            token: "secret".to_string(),
            default_broadcast: None,
        });
        let app = Router::new()
            .route("/healthz", get(healthz))
            .route("/v1/wake", post(wake))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let health = client
            .get(format!("http://{addr}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);

        let unauthorized = client
            .post(format!("http://{addr}/v1/wake"))
            .json(&json!({"mac": "02:00:00:00:00:01"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        // Authorized request with a bogus broadcast target: the packet is sent
        // (to 127.0.0.1 here) and the agent reports success.
        let ok = client
            .post(format!("http://{addr}/v1/wake"))
            .bearer_auth("secret")
            .json(&json!({"mac": "02:00:00:00:00:01", "broadcast": "127.0.0.1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        let bad_mac = client
            .post(format!("http://{addr}/v1/wake"))
            .bearer_auth("secret")
            .json(&json!({"mac": "nope"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_mac.status(), StatusCode::BAD_REQUEST);

        server.abort();
    }
}