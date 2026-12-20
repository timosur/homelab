//! `wol-proxy agent`: hostNetwork relay that sends the WoL magic packet.
//!
//! The agent runs on an always-on node and serves `POST /v1/wake` with a
//! bearer token. The request carries the target MAC and an optional broadcast
//! address; the agent sends the UDP packet from its own network position.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::{parse_target_addr, AgentConfig};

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
    /// Broadcast addresses this agent is allowed to send to. A caller may
    /// not redirect the magic packet to arbitrary addresses: `None` allows
    /// the configured default (and the limited broadcast) only.
    allowed_broadcasts: Vec<std::net::Ipv4Addr>,
}

/// Run the agent server until shutdown.
pub async fn serve(config: &AgentConfig) -> Result<(), String> {
    let listen =
        parse_target_addr(&config.listen, "agent listen").map_err(|err| format!("agent: {err}"))?;
    let token = crate::config::resolve_agent_token(config)
        .map_err(|err| format!("agent: {err}"))?
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "agent: a bearer token is required (token or tokenFile)".to_string())?;

    let state = Arc::new(Agent {
        token,
        default_broadcast: config.default_broadcast.clone(),
        allowed_broadcasts: config
            .default_broadcast
            .as_deref()
            .and_then(|value| value.parse::<std::net::Ipv4Addr>().ok())
            .into_iter()
            .collect(),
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
    // Raw body: authenticate before parsing anything a caller sent.
    body: axum::body::Bytes,
) -> Result<axum::response::Response, axum::response::Response> {
    if !authorized(&headers, &agent.token) {
        tracing::warn!("agent rejected an unauthenticated wake request");
        return Err(unauthorized());
    }
    let request: WakeRequest = serde_json::from_slice(&body)
        .map_err(|err| bad_request(&format!("invalid JSON body: {err}")))?;
    let mac = crate::config::parse_mac(&request.mac)
        .ok_or_else(|| bad_request("mac must be six hex bytes"))?;
    let broadcast = match &request.broadcast {
        Some(value) => {
            let broadcast = value
                .parse::<std::net::Ipv4Addr>()
                .map_err(|_| bad_request("broadcast must be an IPv4 address"))?;
            // The agent only sends to its configured broadcast address(es);
            // a caller cannot redirect the packet elsewhere.
            if agent.allowed_broadcasts.contains(&broadcast) {
                broadcast
            } else {
                return Err(bad_request(
                    "broadcast is not one of the agent's configured addresses",
                ));
            }
        }
        None => agent
            .default_broadcast
            .as_deref()
            .and_then(|value| value.parse().ok())
            .unwrap_or(std::net::Ipv4Addr::new(255, 255, 255, 255)),
    };
    if let Err(err) = crate::wol::send_magic_packet(&mac, broadcast, 9).await {
        tracing::error!("agent could not send magic packet: {err}");
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": "could not send the magic packet"})),
        )
            .into_response());
    }
    tracing::info!(mac = %crate::config::format_mac(&mac), "agent sent magic packet");
    Ok(axum::Json(WakeResponse { status: "sent" }).into_response())
}

fn unauthorized() -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(json!({"error": "missing or invalid bearer token"})),
    )
        .into_response()
}

fn bad_request(message: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        axum::Json(json!({"error": message})),
    )
        .into_response()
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
            default_broadcast: Some("127.0.0.1".to_string()),
            allowed_broadcasts: vec!["127.0.0.1".parse().unwrap()],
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

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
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

        // Authentication happens before body parsing: a garbage body without
        // a token must not reveal a parse error.
        let unauthenticated_garbage = client
            .post(format!("http://{addr}/v1/wake"))
            .body("not json at all")
            .send()
            .await
            .unwrap();
        assert_eq!(unauthenticated_garbage.status(), StatusCode::UNAUTHORIZED);

        // Authorized request without a broadcast: the configured default is
        // used (to 127.0.0.1 here) and the agent reports success.
        let ok = client
            .post(format!("http://{addr}/v1/wake"))
            .bearer_auth("secret")
            .json(&json!({"mac": "02:00:00:00:00:01"}))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        // The configured broadcast address is accepted explicitly.
        let ok_explicit = client
            .post(format!("http://{addr}/v1/wake"))
            .bearer_auth("secret")
            .json(&json!({"mac": "02:00:00:00:00:01", "broadcast": "127.0.0.1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_explicit.status(), StatusCode::OK);

        // A broadcast outside the configured addresses is rejected.
        let outside = client
            .post(format!("http://{addr}/v1/wake"))
            .bearer_auth("secret")
            .json(&json!({"mac": "02:00:00:00:00:01", "broadcast": "192.0.2.255"}))
            .send()
            .await
            .unwrap();
        assert_eq!(outside.status(), StatusCode::BAD_REQUEST);

        // With authentication, a bad body or MAC is a 400.
        let garbage = client
            .post(format!("http://{addr}/v1/wake"))
            .bearer_auth("secret")
            .body("not json at all")
            .send()
            .await
            .unwrap();
        assert_eq!(garbage.status(), StatusCode::BAD_REQUEST);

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
