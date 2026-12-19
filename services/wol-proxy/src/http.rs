//! HTTP trigger: a reverse proxy that wakes a node on demand.
//!
//! Port of `wol_proxy/proxy.py` (`NodeGroupProxy`): requests are routed by
//! the `Host` header to per-host upstream targets with path-prefix overrides,
//! hop-by-hop headers are stripped in both directions, bodies are streamed
//! with a 100 MiB cap, WebSocket requests are relayed with subprotocol
//! negotiation, cached GET paths answer while the node is asleep, and
//! `GET /wol-proxy/status` reports the node state for the wake page
//! (`wol_proxy/wake_page.py`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::extract::{FromRequestParts, Request, State};
use axum::http::header::{CONTENT_TYPE, HOST, RETRY_AFTER, UPGRADE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures_util::{SinkExt, Stream, StreamExt};
use serde_json::json;

use crate::activity::{ActivityTracker, InMemoryActivity};
use crate::config::{parse_target_addr, HttpTriggerConfig, WakeMode};
use crate::node::{Node, Phase};
use crate::wake_page::{self, WakePage};

/// Path of the status endpoint every trigger listener serves.
pub const STATUS_PATH: &str = "/wol-proxy/status";

/// Bodies relayed in either direction are capped at 100 MiB, mirroring the
/// Python proxy's `max_msg_size` limits.
pub const MAX_BODY_BYTES: usize = 100 * 1024 * 1024;

/// Hop-by-hop headers stripped from proxied requests and responses, the
/// `HOP_BY_HOP_HEADERS` set of `wol_proxy/proxy.py`. `host` and
/// `content-length` are stripped separately: the client stack sets its own.
const HOP_BY_HOP_HEADERS: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// WebSocket handshake headers the relay replaces with its own when
/// connecting upstream (Python `proxy_websocket` pops exactly these).
const WEBSOCKET_HANDSHAKE_HEADERS: [&str; 4] = [
    "sec-websocket-extensions",
    "sec-websocket-key",
    "sec-websocket-protocol",
    "sec-websocket-version",
];

/// Bind and serve one HTTP trigger listener.
pub async fn serve(
    config: HttpTriggerConfig,
    node: Node,
    activity: Arc<InMemoryActivity>,
) -> Result<(), String> {
    let state = TriggerState::new(&config, node, activity)?;
    let listen = parse_target_addr(&config.listen, "http trigger listen")?;
    let app = Router::new().fallback(handle).with_state(state);

    let addr = format!("{}:{}", listen.host, listen.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|err| format!("cannot bind http trigger {addr}: {err}"))?;
    tracing::info!(addr = %addr, node = %config.node, "http trigger listening");
    axum::serve(listener, app)
        .await
        .map_err(|err| format!("http trigger server error: {err}"))
}

/// Shared state of one trigger listener.
#[derive(Clone)]
pub struct TriggerState {
    inner: Arc<Inner>,
}

struct Inner {
    node: Node,
    wake_mode: WakeMode,
    /// Hostname (lowercased) -> routing config.
    hosts: HashMap<String, crate::config::HostRouteConfig>,
    wake_page: WakePage,
    cached_paths: HashSet<String>,
    /// Cached path -> last successful upstream body (or the configured
    /// default), guarded by a mutex that is never held across an await.
    cache: StdMutex<BTreeMap<String, String>>,
    client: reqwest::Client,
    activity: Arc<InMemoryActivity>,
}

impl TriggerState {
    pub fn new(
        config: &HttpTriggerConfig,
        node: Node,
        activity: Arc<InMemoryActivity>,
    ) -> Result<TriggerState, String> {
        let hosts = config
            .hosts
            .iter()
            .map(|host| (host.hostname.to_ascii_lowercase(), host.clone()))
            .collect();
        let client = reqwest::Client::builder()
            // Mirror the Python proxy: a connect timeout, no total timeout —
            // streaming responses may run forever.
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|err| format!("http trigger client: {err}"))?;
        Ok(TriggerState {
            inner: Arc::new(Inner {
                node,
                wake_mode: config.wake_mode.clone(),
                hosts,
                wake_page: config.wake_page.clone(),
                cached_paths: config.cached_paths.iter().cloned().collect(),
                cache: StdMutex::new(
                    config
                        .cached_path_defaults
                        .iter()
                        .map(|(path, body)| (path.clone(), body.clone()))
                        .collect(),
                ),
                client,
                activity,
            }),
        })
    }

    fn node_name(&self) -> String {
        self.inner.node.name().to_string()
    }
}

/// The request handler of one trigger listener.
async fn handle(State(state): State<TriggerState>, req: Request) -> Response {
    let path = req.uri().path().to_string();

    // The status endpoint is served on every trigger, whatever the node state.
    if path == STATUS_PATH {
        return status_response(&state);
    }

    let host = request_host(&req);
    let Some(route) = state.inner.hosts.get(&host) else {
        // Same message as the Python proxy's unknown-host response.
        return (StatusCode::NOT_FOUND, format!("Unknown host: {host}")).into_response();
    };

    // Wake handling, per the configured mode.
    match state.inner.wake_mode {
        WakeMode::Blocking => {
            if let Err(err) = state.inner.node.wake().await {
                state.inner.activity.touch(&state.node_name());
                // A cached GET may still answer while the node is asleep.
                if let Some(response) = cached_response(&state, req.method(), &path) {
                    return response;
                }
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("Failed to wake node: {err}"),
                )
                    .into_response();
            }
        }
        WakeMode::WakePage => match state.inner.node.phase() {
            Phase::Ready => {}
            Phase::Waking => return starting_response(&state, &req, &host),
            Phase::Sleeping => {
                // Kick off the wake in the background; `Node` makes it
                // single-flight, so concurrent requests share one wake.
                let node = state.inner.node.clone();
                tokio::spawn(async move {
                    let _ = node.wake().await;
                });
                return starting_response(&state, &req, &host);
            }
        },
    }

    let target = route.resolve_target(&path).to_string();
    if is_websocket(&req) {
        proxy_websocket(&state, &target, req).await
    } else {
        proxy_http(&state, &target, req, &path).await
    }
}

/// `GET /wol-proxy/status`: the node phase and name, polled by the wake page.
fn status_response(state: &TriggerState) -> Response {
    let node_state = match state.inner.node.phase() {
        Phase::Sleeping => "sleeping",
        Phase::Waking => "waking",
        Phase::Ready => "ready",
    };
    axum::Json(json!({"state": node_state, "node": state.inner.node.name()})).into_response()
}

/// The response while the node is not ready: GET gets the wake page,
/// everything else a retryable 503 (Python: `Retry-After: 5`).
fn starting_response(state: &TriggerState, req: &Request, host: &str) -> Response {
    state.inner.activity.touch(&state.node_name());
    if req.method() == Method::GET && !is_websocket(req) {
        (
            StatusCode::OK,
            [(CONTENT_TYPE, "text/html; charset=utf-8")],
            wake_page::render(&state.inner.wake_page, host),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [(RETRY_AFTER, "5")],
            "Backend is starting; retry this request shortly",
        )
            .into_response()
    }
}

/// The cached response for a GET request to a cached path, if one is known.
fn cached_response(state: &TriggerState, method: &Method, path: &str) -> Option<Response> {
    if *method != Method::GET || !state.inner.cached_paths.contains(path) {
        return None;
    }
    let cache = state
        .inner
        .cache
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let body = cache.get(path)?;
    Some(
        (
            StatusCode::OK,
            [(CONTENT_TYPE, "application/json")],
            body.clone(),
        )
            .into_response(),
    )
}

/// Forward an HTTP request to the upstream target and stream the response
/// back, recording activity until the response body finishes.
async fn proxy_http(state: &TriggerState, target: &str, req: Request, path: &str) -> Response {
    let node = state.node_name();
    state.inner.activity.request_started(&node);

    let response = proxy_http_inner(state, target, req, path, &node).await;
    // Streamed bodies defer the finish to their stream wrapper.
    if response.extensions().get::<DeferredFinish>().is_none() {
        state.inner.activity.request_finished(&node);
    }
    response
}

/// Marker extension: the response body finishes the request when its stream
/// ends, so `proxy_http` must not finish it twice.
#[derive(Clone, Copy)]
struct DeferredFinish;

async fn proxy_http_inner(
    state: &TriggerState,
    target: &str,
    req: Request,
    path: &str,
    node: &str,
) -> Response {
    // Owned copies for the streamed body wrapper (which outlives this call).
    let activity = state.inner.activity.clone();
    let node_name = node.to_string();
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let is_cached = method == Method::GET && state.inner.cached_paths.contains(path);

    // The request body is buffered up to the 100 MiB cap.
    let body = match axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds the 100 MiB limit",
            )
                .into_response()
        }
    };

    let url = format!("http://{target}{uri}");
    let mut builder = state.inner.client.request(method.clone(), &url);
    for (name, value) in &headers {
        if is_excluded_request_header(name, &headers) {
            continue;
        }
        builder = builder.header(name.clone(), value.clone());
    }

    let request = match builder.body(body).build() {
        Ok(request) => request,
        Err(_) => return bad_gateway(),
    };

    let upstream = match state.inner.client.execute(request).await {
        Ok(upstream) => upstream,
        Err(err) => {
            tracing::warn!(node = %node, target = %target, "upstream request failed: {err}");
            // A cached GET may still answer while the upstream is down.
            if let Some(response) = cached_response(state, &method, path) {
                return response;
            }
            return (StatusCode::BAD_GATEWAY, "Upstream service unavailable").into_response();
        }
    };

    // Cacheable endpoints: read the full body and cache it (Python
    // ProxyBackend: only 200 responses are cached). The body is consumed
    // here, so this branch must always return.
    if is_cached && upstream.status() == StatusCode::OK {
        let body = upstream.bytes().await.unwrap_or_default();
        let text = String::from_utf8_lossy(&body).to_string();
        state
            .inner
            .cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(path.to_string(), text);
        return (
            StatusCode::OK,
            [(CONTENT_TYPE, "application/json")],
            axum::body::Body::from(body),
        )
            .into_response();
    }

    // Stream the response back; the activity tracker finishes the request
    // when the body stream ends. Content-length is dropped: the client stack
    // frames the stream itself (Python strips it for the same reason).
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = Response::builder().status(status);
    for (name, value) in upstream.headers() {
        if is_excluded_response_header(name) {
            continue;
        }
        response = response.header(name.clone(), value.clone());
    }
    let touch_stream = {
        let activity = activity.clone();
        let node_name = node_name.clone();
        upstream.bytes_stream().map(move |chunk| {
            activity.touch(&node_name);
            chunk
        })
    };
    let response = response
        .body(axum::body::Body::from_stream(ActivityStream {
            inner: touch_stream,
            activity,
            node: node_name,
        }))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(axum::body::Body::from("Upstream service unavailable"))
                .unwrap()
        });
    let mut response = response;
    response.extensions_mut().insert(DeferredFinish);
    response
}

fn is_excluded_request_header(name: &HeaderName, headers: &HeaderMap) -> bool {
    let name = name.as_str();
    if HOP_BY_HOP_HEADERS.contains(&name) || name == "host" || name == "content-length" {
        return true;
    }
    // Tokens listed in the Connection header are hop-by-hop too.
    connection_tokens(headers).contains(name)
}

fn is_excluded_response_header(name: &HeaderName) -> bool {
    let name = name.as_str();
    HOP_BY_HOP_HEADERS.contains(&name) || name == "content-length"
}

fn connection_tokens(headers: &HeaderMap) -> HashSet<String> {
    headers
        .get_all("connection")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|token| token.trim().to_ascii_lowercase())
        .collect()
}

fn request_host(req: &Request) -> String {
    req.headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn is_websocket(req: &Request) -> bool {
    req.headers()
        .get(UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

/// A stream wrapper that records activity: every chunk is activity, and the
/// request finishes when the stream ends (however it ends).
struct ActivityStream<S> {
    inner: S,
    activity: Arc<InMemoryActivity>,
    node: String,
}

impl<S> Stream for ActivityStream<S>
where
    S: Stream + Unpin,
{
    type Item = S::Item;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.inner)
            .poll_next(cx)
            .map(|item| {
                match &item {
                    Some(_) => self.activity.touch(&self.node),
                    None => self.activity.request_finished(&self.node),
                };
                item
            })
    }
}

/// Relay a WebSocket request: connect upstream first (so a dead upstream is
/// a 502, not a broken upgrade), then relay messages in both directions
/// until either side finishes. Port of `proxy_websocket`/`relay_websocket`
/// from `wol_proxy/proxy.py`, including the subprotocol negotiation: the
/// upstream's chosen protocol is offered to the client.
async fn proxy_websocket(state: &TriggerState, target: &str, req: Request) -> Response {
    let node = state.node_name();
    state.inner.activity.request_started(&node);

    // Non-upgrade outcomes (400, 502) finish immediately; an upgraded
    // connection carries the DeferredFinish marker and finishes when the
    // relay ends.
    let response = proxy_websocket_inner(state, target, req, &node).await;
    if response.extensions().get::<DeferredFinish>().is_none() {
        state.inner.activity.request_finished(&node);
    }
    response
}

async fn proxy_websocket_inner(
    state: &TriggerState,
    target: &str,
    req: Request,
    node: &str,
) -> Response {
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/")
        .to_string();
    // Validate the client handshake before touching the network.
    let (mut parts, _body) = req.into_parts();
    let upgrade =
        match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
            Ok(upgrade) => upgrade,
            Err(rejection) => return rejection.into_response(),
        };

    // Build the upstream handshake request: required WebSocket headers plus
    // the forwarded request headers, minus everything hop-by-hop.
    let mut builder = axum::http::request::Builder::new()
        .method(Method::GET)
        .uri(format!("ws://{target}{path_and_query}"))
        .header("host", target)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header(
            "sec-websocket-key",
            tokio_tungstenite::tungstenite::handshake::client::generate_key(),
        );
    let mut protocols: Vec<String> = Vec::new();
    for (name, value) in parts.headers.iter() {
        let name = name.as_str();
        // The subprotocols the client offered travel to the upstream so it
        // can choose one (handled before the generic handshake-header skip).
        if name == "sec-websocket-protocol" {
            if let Ok(value) = value.to_str() {
                protocols.extend(
                    value
                        .split(',')
                        .map(|protocol| protocol.trim().to_string())
                        .filter(|protocol| !protocol.is_empty()),
                );
            }
            continue;
        }
        if HOP_BY_HOP_HEADERS.contains(&name)
            || WEBSOCKET_HANDSHAKE_HEADERS.contains(&name)
            || name == "host"
            || name == "content-length"
        {
            continue;
        }
        builder = builder.header(name, value);
    }
    if !protocols.is_empty() {
        builder = builder.header("sec-websocket-protocol", protocols.join(","));
    }
    let request = match builder.body(()) {
        Ok(request) => request,
        Err(_) => return bad_gateway(),
    };

    // Connect upstream before finalizing the upgrade: a dead upstream must
    // answer 502, not a broken WebSocket handshake.
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_BODY_BYTES));
    let (upstream, handshake) = match tokio_tungstenite::connect_async_with_config(
        request,
        Some(config),
        false,
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(node = %node, target = %target, "upstream websocket connect failed: {err}");
            return bad_gateway();
        }
    };
    // The protocol the upstream chose (if any) is what the client sees.
    let negotiated = handshake
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(',').next().unwrap_or("").trim().to_string())
        .filter(|value| !value.is_empty());

    let upgrade = match negotiated {
        // `protocols()` matches the chosen protocol against the protocols
        // the client offered; the upstream already chose it, so set it
        // directly instead.
        Some(protocol) => match HeaderValue::from_str(&protocol) {
            Ok(header) => {
                let mut upgrade = upgrade.max_message_size(MAX_BODY_BYTES);
                upgrade.set_selected_protocol(header);
                upgrade
            }
            Err(_) => upgrade.max_message_size(MAX_BODY_BYTES),
        },
        None => upgrade.max_message_size(MAX_BODY_BYTES),
    };
    let activity = state.inner.activity.clone();
    let node_name = node.to_string();
    let mut response = upgrade.on_upgrade(move |downstream| {
        let activity = activity.clone();
        let node_name = node_name.clone();
        async move {
            relay_websocket(activity.clone(), node_name.clone(), downstream, upstream).await;
            activity.request_finished(&node_name);
        }
    });
    response.extensions_mut().insert(DeferredFinish);
    response
}

/// Relay messages in both directions until either side finishes (Python
/// `relay_websocket` + `asyncio.wait(FIRST_COMPLETED)`, then close). Text
/// and binary messages are forwarded; ping/pong are handled by the WebSocket
/// implementations; a close from either side ends the relay.
async fn relay_websocket(
    activity: Arc<InMemoryActivity>,
    node: String,
    mut downstream: axum::extract::ws::WebSocket,
    mut upstream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    use axum::extract::ws::{Message as DownMessage, Utf8Bytes as DownUtf8};
    use tokio_tungstenite::tungstenite::Message as UpMessage;

    loop {
        tokio::select! {
            message = upstream.next() => {
                let message = match message {
                    Some(Ok(message)) => message,
                    // Upstream ended (or errored): stop relaying.
                    _ => break,
                };
                activity.touch(&node);
                let message = match message {
                    UpMessage::Text(text) => DownMessage::Text(DownUtf8::from(text.as_str())),
                    UpMessage::Binary(data) => DownMessage::Binary(data),
                    // Close ends the relay; ping/pong are answered by the stacks.
                    UpMessage::Close(_) | UpMessage::Ping(_) | UpMessage::Pong(_) | UpMessage::Frame(_) => break,
                };
                if downstream.send(message).await.is_err() {
                    break;
                }
            }
            message = downstream.recv() => {
                let message = match message {
                    Some(Ok(message)) => message,
                    // Downstream ended (or errored): stop relaying.
                    _ => break,
                };
                activity.touch(&node);
                let message = match message {
                    DownMessage::Text(text) => UpMessage::Text(text.as_str().into()),
                    DownMessage::Binary(data) => UpMessage::Binary(data),
                    DownMessage::Close(_) | DownMessage::Ping(_) | DownMessage::Pong(_) => break,
                };
                if upstream.send(message).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = downstream.close().await;
}

fn bad_gateway() -> Response {
    (StatusCode::BAD_GATEWAY, "Upstream service unavailable").into_response()
}
