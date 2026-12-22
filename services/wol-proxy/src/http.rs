//! HTTP trigger: a reverse proxy that wakes a node on demand.
//!
//! Port of `wol_proxy/proxy.py` (`NodeGroupProxy`): requests are routed by
//! the `Host` header to per-host upstream targets with path-prefix overrides,
//! hop-by-hop headers are stripped in both directions, bodies of any size are
//! streamed, WebSocket requests are relayed with subprotocol
//! negotiation, cached GET paths answer while the node is asleep, and
//! `GET /wol-proxy/status` reports the node state for the wake page
//! (`wol_proxy/wake_page.py`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::body::HttpBody;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::header::{
    ACCEPT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HOST, RETRY_AFTER, TRANSFER_ENCODING, UPGRADE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures_util::{SinkExt, Stream, StreamExt};
use serde_json::json;

use crate::activity::{ActivityTracker, InMemoryActivity};
use crate::config::{parse_target_addr, HttpTriggerConfig, WakeMode, CATCH_ALL_HOST};
use crate::node::{Node, Phase};
use crate::wake_page::{self, WakePage};

/// Path of the status endpoint every trigger listener serves.
pub const STATUS_PATH: &str = "/wol-proxy/status";

/// WebSocket messages are capped at 100 MiB in either direction, mirroring the
/// Python proxy's `max_msg_size`. HTTP bodies are streamed without a cap.
pub const MAX_WS_MESSAGE_BYTES: usize = 100 * 1024 * 1024;

/// Hop-by-hop headers stripped from proxied requests and responses, the
/// `HOP_BY_HOP_HEADERS` set of `wol_proxy/proxy.py`. `host` and the request's
/// `content-length` are handled separately (see `proxy_http_inner`).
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
            // The upstream targets are in-cluster/LAN services; a proxy
            // advertised in the environment must never intercept them.
            .no_proxy()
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
    let hosts = &state.inner.hosts;
    let Some(route) = hosts.get(&host).or_else(|| hosts.get(CATCH_ALL_HOST)) else {
        // Same message as the Python proxy's unknown-host response.
        return (StatusCode::NOT_FOUND, format!("Unknown host: {host}")).into_response();
    };

    // UIs poll the cached paths: while the node is not ready they are answered
    // from the cache at once, without a wake and without counting as activity.
    let cached = cached_response(&state, req.method(), &path);
    let node_ready = cached.is_some() && state.inner.node.ensure_ready().await;
    if let (Some(cached), false) = (cached, node_ready) {
        return cached;
    }

    // One guard per proxied request: it finishes the request when dropped,
    // however the request ends (handled, aborted, or dropped future).
    // It starts before the wake, so the sleep coordinator never suspends the
    // node a request is still waiting for.
    let mut guard = Some(ActivityGuard::new(
        state.inner.activity.clone(),
        &state.node_name(),
    ));

    if !node_ready {
        // Wake handling, per the configured mode.
        match state.inner.wake_mode {
            WakeMode::Blocking => {
                if let Err(err) = state.inner.node.wake().await {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!("Failed to wake node: {err}"),
                    )
                        .into_response();
                }
            }
            WakeMode::WakePage => {
                // `Ready` is not trusted blindly: `ensure_ready` re-checks the
                // readiness at most once per window and falls back into the
                // wake flow when the node went away. Not-ready answers with
                // the wake flow; the wake itself is single-flight in `Node`.
                if !state.inner.node.ensure_ready().await {
                    let node = state.inner.node.clone();
                    tokio::spawn(async move {
                        let _ = node.wake().await;
                    });
                    return starting_response(&state, &req, &host);
                }
            }
        }
    }

    let target = route.resolve_target(&path).to_string();
    let method = req.method().clone();
    let websocket = is_websocket(&req);
    let mut response = if websocket {
        proxy_websocket(&state, &target, req, &mut guard).await
    } else {
        proxy_http(&state, &target, req, &path, &mut guard).await
    };
    if response.extensions().get::<UpstreamGone>().is_some()
        && matches!(state.inner.wake_mode, WakeMode::WakePage)
    {
        // The upstream refused the connection: the node went away after
        // the wake flow believed it was ready (the proxy paths already
        // marked it asleep). Run the wake flow for this request.
        let node = state.inner.node.clone();
        tokio::spawn(async move {
            let _ = node.wake().await;
        });
        response = starting_response_for(&state, &method, websocket, &host);
    }
    response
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
    starting_response_for(state, req.method(), is_websocket(req), host)
}

/// The not-ready response for a request whose method and upgrade state are
/// already known (used by the upstream-gone fallback after the request was
/// consumed).
fn starting_response_for(
    state: &TriggerState,
    method: &Method,
    websocket: bool,
    host: &str,
) -> Response {
    state.inner.activity.touch(&state.node_name());
    if *method == Method::GET && !websocket {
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
/// back, recording activity until the response body finishes (or the request
/// is aborted). The guard finishes the request unless the streamed response
/// moved it into its body.
async fn proxy_http(
    state: &TriggerState,
    target: &str,
    req: Request,
    path: &str,
    guard: &mut Option<ActivityGuard>,
) -> Response {
    let node = state.node_name();
    let response = proxy_http_inner(state, target, req, path, &node, guard).await;
    // A streamed response took the guard into its body; every other
    // response finishes the request here (the drop of a live guard).
    guard.take();
    response
}

async fn proxy_http_inner(
    state: &TriggerState,
    target: &str,
    req: Request,
    path: &str,
    node: &str,
    guard: &mut Option<ActivityGuard>,
) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let is_cached = method == Method::GET && state.inner.cached_paths.contains(path);

    let body = req.into_body();
    // The length comes from hyper's framing of the incoming body (which it
    // enforces), never from the raw header: exactly one of `Content-Length`
    // and `Transfer-Encoding` goes upstream, and it always matches the body.
    let length = body.size_hint().exact();

    // The upstream URL is built from the request target's path and query
    // only: an absolute-form target must not drag its scheme and authority
    // into the upstream URL (a bare `path_and_query()` falls back to `/`).
    let path_and_query = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let url = format!("http://{target}{path_and_query}");
    let mut builder = state.inner.client.request(method.clone(), &url);
    for (name, value) in &headers {
        if is_excluded_request_header(name, &headers) {
            continue;
        }
        // The cache keeps plain text and is served without Content-Encoding.
        if is_cached && name == ACCEPT_ENCODING {
            continue;
        }
        builder = builder.header(name.clone(), value.clone());
    }
    builder = match length {
        // The client sent neither a body nor a length: add none either.
        Some(0) if !headers.contains_key(CONTENT_LENGTH) => builder,
        Some(length) => builder.header(CONTENT_LENGTH, length),
        None => builder.header(TRANSFER_ENCODING, "chunked"),
    };
    if length != Some(0) {
        builder = builder.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }

    let request = match builder.build() {
        Ok(request) => request,
        Err(_) => return bad_gateway(),
    };

    let upstream = match state.inner.client.execute(request).await {
        Ok(upstream) => upstream,
        Err(err) => {
            tracing::warn!(node = %node, target = %target, "upstream request failed: {err}");
            // Only an upstream *connect* error (connection refused, connect
            // timeout, unreachable — `reqwest::Error::is_connect`) means the
            // node went away: mark it asleep so the next request runs the
            // wake flow (wake-page mode turns this request itself into the
            // wake page). A failure after the connection was up (5xx is a
            // successful exchange; a mid-stream reset) says nothing about
            // the node's power state and must not mark it asleep.
            if err.is_connect() {
                state.inner.node.mark_asleep();
            }
            // A cached GET may still answer while the upstream is down.
            if let Some(response) = cached_response(state, &method, path) {
                return response;
            }
            return upstream_gone();
        }
    };

    // Cacheable endpoints: read the full body and cache it (Python
    // ProxyBackend: only 200 responses are cached). The body is consumed
    // here, so this branch must always return.
    if is_cached && upstream.status() == StatusCode::OK {
        let body = match upstream.bytes().await {
            Ok(body) => body,
            Err(err) => {
                tracing::warn!(node = %node, target = %target, "upstream response failed: {err}");
                return bad_gateway();
            }
        };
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

    // Stream the response back; the guard inside the stream wrapper finishes
    // the request when the body stream ends or is dropped (client abort,
    // upstream error). The upstream's Content-Length is kept (also for HEAD):
    // the body passes through unchanged, and hyper already dropped the header
    // when the upstream sent Transfer-Encoding as well.
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = Response::builder().status(status);
    // Tokens named in the upstream's Connection header are hop-by-hop too.
    let connection_tokens = connection_tokens(upstream.headers());
    for (name, value) in upstream.headers() {
        if is_excluded_response_header(name, &connection_tokens) {
            continue;
        }
        response = response.header(name.clone(), value.clone());
    }
    let guard = guard.take().expect("the request guard is live");
    response
        .body(axum::body::Body::from_stream(ActivityStream {
            inner: upstream.bytes_stream(),
            guard,
        }))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(axum::body::Body::from("Upstream service unavailable"))
                .unwrap()
        })
}

fn is_excluded_request_header(name: &HeaderName, headers: &HeaderMap) -> bool {
    let name = name.as_str();
    if HOP_BY_HOP_HEADERS.contains(&name) || name == "host" || name == "content-length" {
        return true;
    }
    // Tokens listed in the Connection header are hop-by-hop too.
    connection_tokens(headers).contains(name)
}

fn is_excluded_response_header(name: &HeaderName, connection_tokens: &HashSet<String>) -> bool {
    let name = name.as_str();
    HOP_BY_HOP_HEADERS.contains(&name) || connection_tokens.contains(name)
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
    // Prefer the `Host` header, trimmed and lowercased. IPv6 literals keep
    // their brackets; the port is split off the rightmost `:` only, so a
    // bracketed literal like `[::1]:80` is never cut at an inner colon.
    let raw = match req.headers().get(HOST) {
        Some(value) => value.to_str().unwrap_or("").trim().to_ascii_lowercase(),
        None => String::new(),
    };
    if !raw.is_empty() {
        return strip_host_port(&raw);
    }
    // No usable `Host` header: the request target's authority is the next
    // option (absolute-form targets carry one; origin-form does not).
    match req.uri().authority() {
        Some(authority) => strip_host_port(&authority.as_str().to_ascii_lowercase()),
        None => String::new(),
    }
}

/// The host part of a `host`, `host:port` or `[v6]`/`[v6]:port` authority:
/// strip the port and the brackets. A bracketed literal is delimited by its
/// closing `]`, so inner colons are never mistaken for a port separator.
fn strip_host_port(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix('[') {
        // Bracketed IPv6 literal: `[...]` or `[...]:port`. The content is
        // `rest[..end]`, e.g. `[::1]` -> `::1`.
        let Some(end) = rest.find(']') else {
            return raw.to_string();
        };
        return rest[..end].to_string();
    }
    // Not bracketed: the port is after the rightmost `:`.
    match raw.rsplit_once(':') {
        Some((host, _)) => host.to_string(),
        None => raw.to_string(),
    }
}

fn is_websocket(req: &Request) -> bool {
    req.headers()
        .get(UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

/// A stream wrapper that records activity: every chunk is activity, and the
/// guard inside finishes the request when the stream ends (however it ends)
/// or is dropped early (client abort, error mid-stream).
struct ActivityStream<S> {
    inner: S,
    guard: ActivityGuard,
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
                if item.is_some() {
                    self.guard.touch();
                } else {
                    // The stream ended: finish the request exactly once.
                    self.guard.finish();
                }
                item
            })
    }
}

/// The activity accounting of one in-flight request. The guard's `Drop`
/// finishes the request exactly once, however the request ends: a response
/// that is fully handled, a client that aborts mid-stream, an upstream that
/// resets mid-stream, or a handler future that is dropped before it finishes
/// (for example an abandoned WebSocket upgrade). Streaming responses and
/// WebSocket relays move the guard into the object that outlives the
/// response; [`ActivityGuard::finish`] releases it early when the request
/// already ended by itself.
struct ActivityGuard {
    activity: Option<(Arc<InMemoryActivity>, String)>,
}

impl ActivityGuard {
    fn new(activity: Arc<InMemoryActivity>, node: &str) -> ActivityGuard {
        activity.request_started(node);
        ActivityGuard {
            activity: Some((activity, node.to_string())),
        }
    }

    fn touch(&self) {
        if let Some((activity, node)) = &self.activity {
            activity.touch(node);
        }
    }

    /// Finish the request now and take the guard out of the accounting; the
    /// drop after this call is a no-op.
    fn finish(&mut self) {
        if let Some((activity, node)) = self.activity.take() {
            activity.request_finished(&node);
        }
    }
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Relay a WebSocket request: connect upstream first (so a dead upstream is
/// a 502, not a broken upgrade), then relay messages in both directions
/// until either side finishes. Port of `proxy_websocket`/`relay_websocket`
/// from `wol_proxy/proxy.py`, including the subprotocol negotiation: the
/// upstream's chosen protocol is offered to the client.
async fn proxy_websocket(
    state: &TriggerState,
    target: &str,
    req: Request,
    guard: &mut Option<ActivityGuard>,
) -> Response {
    let node = state.node_name();
    // Non-upgrade outcomes (400, 502) finish here; an upgraded connection
    // carries the guard into the relay task, which finishes it when the
    // relay ends.
    let response = proxy_websocket_inner(state, target, req, &node, guard).await;
    guard.take();
    response
}

async fn proxy_websocket_inner(
    state: &TriggerState,
    target: &str,
    req: Request,
    node: &str,
    guard: &mut Option<ActivityGuard>,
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
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES));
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
                let mut upgrade = upgrade.max_message_size(MAX_WS_MESSAGE_BYTES);
                upgrade.set_selected_protocol(header);
                upgrade
            }
            Err(_) => upgrade.max_message_size(MAX_WS_MESSAGE_BYTES),
        },
        None => upgrade.max_message_size(MAX_WS_MESSAGE_BYTES),
    };
    // The guard moves into the upgrade closure and from there into the relay
    // task: the request finishes when the relay ends, when a side aborts
    // mid-relay, or when the upgrade is never completed (the closure drops
    // with the guard) — every exit path goes through the guard's Drop.
    let guard = guard.take().expect("the request guard is live");
    upgrade.on_upgrade(move |downstream| async move {
        relay_websocket(guard, downstream, upstream).await;
    })
}

/// Relay messages in both directions until either side finishes (Python
/// `relay_websocket` + `asyncio.wait(FIRST_COMPLETED)`, then close). Text and
/// binary messages are forwarded; control frames (ping/pong) are activity and
/// keep the connection open; a close from either side is forwarded to the
/// other with its code and reason, then ends the relay. The guard inside
/// finishes the request when the relay ends — including when this future is
/// dropped mid-relay (an aborted side).
async fn relay_websocket(
    guard: ActivityGuard,
    mut downstream: axum::extract::ws::WebSocket,
    mut upstream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    use axum::extract::ws::{
        CloseFrame as DownClose, Message as DownMessage, Utf8Bytes as DownUtf8,
    };
    use tokio_tungstenite::tungstenite::protocol::CloseFrame as UpClose;
    use tokio_tungstenite::tungstenite::Message as UpMessage;

    loop {
        tokio::select! {
            message = upstream.next() => {
                let message = match message {
                    Some(Ok(message)) => message,
                    // Upstream ended (or errored): stop relaying.
                    _ => break,
                };
                // Every frame from upstream is activity, control frames too.
                guard.touch();
                let message = match message {
                    UpMessage::Text(text) => DownMessage::Text(DownUtf8::from(text.as_str())),
                    UpMessage::Binary(data) => DownMessage::Binary(data),
                    // Control frames travel through; the WebSocket stacks
                    // answer pings and acknowledge pongs themselves.
                    UpMessage::Ping(data) => DownMessage::Ping(data),
                    UpMessage::Pong(data) => DownMessage::Pong(data),
                    // Raw frames carry no semantic content; ignore them
                    // (tungstenite's own recommendation) but stay alive.
                    UpMessage::Frame(_) => continue,
                    // A close from upstream ends the relay after being
                    // forwarded with its code and reason.
                    UpMessage::Close(frame) => {
                        let message = match frame {
                            Some(frame) => DownMessage::Close(Some(DownClose {
                                code: frame.code.into(),
                                reason: DownUtf8::from(frame.reason.as_str()),
                            })),
                            None => DownMessage::Close(None),
                        };
                        let _ = downstream.send(message).await;
                        break;
                    }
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
                guard.touch();
                let message = match message {
                    DownMessage::Text(text) => UpMessage::Text(text.as_str().into()),
                    DownMessage::Binary(data) => UpMessage::Binary(data),
                    DownMessage::Ping(data) => UpMessage::Ping(data),
                    DownMessage::Pong(data) => UpMessage::Pong(data),
                    // A close from downstream ends the relay after being
                    // forwarded with its code and reason.
                    DownMessage::Close(frame) => {
                        let message = match frame {
                            Some(frame) => UpMessage::Close(Some(UpClose {
                                code: frame.code.into(),
                                reason: frame.reason.as_str().into(),
                            })),
                            None => UpMessage::Close(None),
                        };
                        let _ = upstream.send(message).await;
                        break;
                    }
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

/// Response extension: the upstream could not be reached, so the node is
/// marked asleep. Wake-page mode turns the request into the wake page;
/// blocking mode keeps the 502 (the cached GET fallback happens earlier).
#[derive(Clone, Copy)]
struct UpstreamGone;

fn upstream_gone() -> Response {
    let mut response = bad_gateway();
    response.extensions_mut().insert(UpstreamGone);
    response
}

#[cfg(test)]
mod tests {
    // Ports the request-handling behavior of NodeGroupProxy
    // (wol_proxy/proxy.py: handle_request/_handle_request, proxy_headers,
    // proxy_websocket/relay_websocket) and the wake-page/coordinated
    // responses covered by wol_proxy/tests/test_coordinated_backend.py.
    // Every test runs an in-process upstream (fake node service) and drives
    // the trigger through a real TCP listener with a fake node.

    use super::*;
    use crate::config::{HostRouteConfig, NodeConfig, PathRouteConfig};
    use axum::body::Bytes;
    use axum::http::HeaderValue;
    use std::sync::Mutex;
    use tokio_tungstenite::tungstenite::client::{ClientRequestBuilder, IntoClientRequest};

    /// Response header the fake upstreams add, to check response relay.
    const HEADER_FOR_TEST: &str = "x-test-header";

    /// A reqwest client that ignores any `HTTP_PROXY`/`HTTPS_PROXY` the
    /// environment advertises: every test target is a loopback listener.
    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("reqwest client builds")
    }

    fn wake_ok(_: Arc<NodeConfig>) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn always_ready(_: Arc<NodeConfig>) -> futures_util::future::BoxFuture<'static, bool> {
        Box::pin(async { true })
    }

    fn node_config() -> NodeConfig {
        NodeConfig {
            name: "desktop".to_string(),
            mac: "02:00:00:00:00:01".to_string(),
            broadcast: None,
            kubernetes_node: None,
            wake: vec![],
            ready: None,
            wake_timeout_seconds: 2,
            ready_poll_seconds: 1,
            sleep: None,
        }
    }

    fn host_config(target: String) -> HostRouteConfig {
        HostRouteConfig {
            hostname: "app.example".to_string(),
            target,
            path_routes: Vec::new(),
        }
    }

    /// Start a trigger listener on an ephemeral port with the given node and
    /// routing; returns its base URL and state.
    async fn start_trigger(
        mode: WakeMode,
        node: Node,
        hosts: Vec<HostRouteConfig>,
        cached_paths: Vec<String>,
    ) -> (String, TriggerState) {
        let config = HttpTriggerConfig {
            listen: "127.0.0.1:0".to_string(),
            node: "desktop".to_string(),
            wake_mode: mode,
            hosts,
            cached_paths,
            cached_path_defaults: BTreeMap::new(),
            wake_page: WakePage::default(),
        };
        let activity = Arc::new(InMemoryActivity::new());
        let state = TriggerState::new(&config, node, activity).unwrap();
        // Bind on an ephemeral port and serve in the background.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state_for_task = state.clone();
        tokio::spawn(async move {
            let app = Router::new().fallback(handle).with_state(state_for_task);
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state)
    }

    #[tokio::test]
    async fn unknown_host_is_a_404_with_the_python_message() {
        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config("127.0.0.1:1".to_string())],
            vec![],
        )
        .await;
        let client = test_client();
        let response = client
            .get(format!("{base}/anything"))
            .header("host", "missing.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.text().await.unwrap(),
            "Unknown host: missing.example"
        );
    }

    #[tokio::test]
    async fn catch_all_host_is_matched_last() {
        const NAMED: &str = "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nnamed";
        const ANY: &str = "HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nany";
        for (host, expected) in [("app.example", "named"), ("10.0.0.1:11434", "any")] {
            let (any, _seen) = raw_upstream("\r\n\r\n", ANY).await;
            let (named, _seen) = raw_upstream("\r\n\r\n", NAMED).await;
            let catch_all = HostRouteConfig {
                hostname: CATCH_ALL_HOST.to_string(),
                ..host_config(any)
            };
            let node = Node::with_fns(node_config(), wake_ok, always_ready);
            let (base, _state) = start_trigger(
                WakeMode::Blocking,
                node,
                vec![catch_all, host_config(named)],
                vec![],
            )
            .await;
            let response = test_client()
                .get(base)
                .header("host", host)
                .send()
                .await
                .unwrap();
            assert_eq!(response.text().await.unwrap(), expected, "{host}");
        }
    }

    #[test]
    fn strip_host_port_splits_the_port_and_unbrackets() {
        assert_eq!(strip_host_port("app.example"), "app.example");
        assert_eq!(strip_host_port("app.example:8080"), "app.example");
        assert_eq!(strip_host_port("[::1]"), "::1");
        assert_eq!(strip_host_port("[::1]:80"), "::1");
        assert_eq!(strip_host_port("[2001:db8::1]:443"), "2001:db8::1");
        // A malformed bracket never loses the input.
        assert_eq!(strip_host_port("[::1"), "[::1");
    }

    #[test]
    fn request_host_trims_and_lowercases_the_header() {
        let request = |host: &str| {
            Request::builder()
                .method(Method::GET)
                .uri("/x")
                .header("host", host)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        // Surrounding whitespace and mixed case are normalised.
        let req = request("  APP.Example  ");
        assert_eq!(request_host(&req), "app.example");
        // A tab is a valid header byte; it must not survive the trim.
        let req = request("\tAPP.example\t");
        assert_eq!(request_host(&req), "app.example");
        // The port is stripped, including from a bracketed IPv6 literal.
        let req = request("App.Example:8080");
        assert_eq!(request_host(&req), "app.example");
        let req = request("[::1]:80");
        assert_eq!(request_host(&req), "::1");
    }

    #[test]
    fn request_host_falls_back_to_the_uri_authority() {
        // No `Host` header: the absolute-form request target's authority is
        // the next option.
        let req = Request::builder()
            .method(Method::GET)
            .uri("http://Fallback.Example:8080/x")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(request_host(&req), "fallback.example");

        // An origin-form request target has no authority: no host at all.
        let req = Request::builder()
            .method(Method::GET)
            .uri("/x")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(request_host(&req), "");

        // The `Host` header wins over the authority.
        let req = Request::builder()
            .method(Method::GET)
            .uri("http://Other.Example/x")
            .header("host", "Chosen.Example")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(request_host(&req), "chosen.example");
    }

    #[tokio::test]
    async fn status_endpoint_reports_the_node_state() {
        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config("127.0.0.1:1".to_string())],
            vec![],
        )
        .await;
        let client = test_client();
        // Sleeping before the first wake.
        let response = client
            .get(format!("{base}{STATUS_PATH}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["state"], json!("sleeping"));
        assert_eq!(body["node"], json!("desktop"));
        // Ready once the state machine ran a wake.
        state.inner.node.wake().await.unwrap();
        let response = client
            .get(format!("{base}{STATUS_PATH}"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["state"], json!("ready"));
    }

    #[tokio::test]
    async fn dead_upstream_after_a_successful_wake_is_a_502() {
        // The wake succeeds (fake node), but nothing listens upstream: the
        // proxy answers 502 "Upstream service unavailable" (Python).
        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config("127.0.0.1:1".to_string())],
            vec![],
        )
        .await;
        let client = test_client();
        let response = client
            .get(format!("{base}/anything"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            response.text().await.unwrap(),
            "Upstream service unavailable"
        );
    }

    #[tokio::test]
    async fn a_request_counts_as_active_while_the_node_wakes() {
        // Otherwise the sleep coordinator could suspend the node again before
        // the request reaches it.
        let (tx, rx) = tokio::sync::watch::channel(false);
        let node = Node::with_fns(
            node_config(),
            move |_| {
                let mut rx = rx.clone();
                Box::pin(async move {
                    let _ = rx.wait_for(|awake| *awake).await;
                    Ok(())
                })
            },
            always_ready,
        );
        let (base, state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config("127.0.0.1:1".to_string())],
            vec![],
        )
        .await;
        let request = tokio::spawn(
            test_client()
                .get(format!("{base}/x"))
                .header("host", "app.example")
                .send(),
        );
        while state.inner.node.phase() != Phase::Waking {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(state.inner.activity.active_requests("desktop"), 1);
        tx.send(true).unwrap();
        request.await.unwrap().unwrap();
        assert_eq!(state.inner.activity.active_requests("desktop"), 0);
    }

    #[tokio::test]
    async fn blocking_wake_failure_is_a_503() {
        let node = Node::with_fns(
            node_config(),
            |_| Box::pin(async { Err("no route to host".to_string()) }),
            |_| Box::pin(async { false }),
        );
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config("127.0.0.1:1".to_string())],
            vec![],
        )
        .await;
        let client = test_client();
        let response = client
            .get(format!("{base}/anything"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.text().await.unwrap().contains("no route to host"));
    }

    #[tokio::test]
    async fn wake_page_ready_node_that_died_answers_the_wake_page_and_wakes() {
        // The node is Ready, its upstream then dies. `Ready` must not be
        // trusted blindly: the request falls into the wake flow (wake page
        // + triggered wake). The triggered wake never finishes here, so
        // the node stays Waking and the next GET is served the wake page.
        use std::sync::atomic::{AtomicBool, Ordering};

        let dead = Arc::new(AtomicBool::new(false));
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dead_for_wake = dead.clone();
        let wake_counter = wakes.clone();
        let node = Node::with_fns(
            node_config(),
            move |_config| {
                let dead_for_wake = dead_for_wake.clone();
                let wake_counter = wake_counter.clone();
                Box::pin(async move {
                    wake_counter.fetch_add(1, Ordering::SeqCst);
                    if dead_for_wake.load(Ordering::SeqCst) {
                        // The node is gone: the wake never completes.
                        std::future::pending::<()>().await;
                    }
                    Ok(())
                })
            },
            |_| Box::pin(async { true }),
        );
        // Nothing listens on the target port: the upstream is gone.
        let (base, state) = start_trigger(
            WakeMode::WakePage,
            node,
            vec![host_config("127.0.0.1:1".to_string())],
            vec![],
        )
        .await;
        // Bring the node up once (a previous request woke it).
        state.inner.node.wake().await.unwrap();
        assert_eq!(state.inner.node.phase(), Phase::Ready);
        // From now on the node is gone: wakes hang.
        dead.store(true, Ordering::SeqCst);

        // The upstream is gone: the request falls into the wake flow.
        let client = test_client();
        let response = client
            .get(format!("{base}/anything"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the dead upstream must turn into the wake page"
        );
        let body = response.text().await.unwrap();
        assert!(body.contains("fetch('/wol-proxy/status')"), "{body}");
        // The wake was triggered: the initial wake plus the fallback wake
        // (single-flight: it stays in flight from here on).
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            2,
            "the wake flow must run exactly one more time"
        );

        // The next GET is served the wake page immediately (Waking).
        let response = client
            .get(format!("{base}/anything"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.text().await.unwrap();
        assert!(body.contains("fetch('/wol-proxy/status')"), "{body}");
        // The in-flight wake is shared: no further wake ran.
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn wake_page_mode_serves_html_to_get_and_503_otherwise() {
        // The wake never finishes, so the node stays asleep/waking.
        let node = Node::with_fns(
            node_config(),
            |_| Box::pin(std::future::pending::<Result<(), String>>()),
            |_| Box::pin(std::future::pending::<bool>()),
        );
        let (base, _state) = start_trigger(
            WakeMode::WakePage,
            node,
            vec![host_config("127.0.0.1:1".to_string())],
            vec![],
        )
        .await;
        let client = test_client();
        // GET: the wake page (which polls /wol-proxy/status).
        let response = client
            .get(format!("{base}/anything"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[CONTENT_TYPE],
            HeaderValue::from_static("text/html; charset=utf-8")
        );
        let body = response.text().await.unwrap();
        assert!(body.contains("fetch('/wol-proxy/status')"), "{body}");

        // Non-GET: retryable 503 with Retry-After: 5.
        let response = client
            .post(format!("{base}/anything"))
            .header("host", "app.example")
            .body("payload")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()[RETRY_AFTER],
            HeaderValue::from_static("5")
        );
    }

    #[tokio::test]
    async fn cached_paths_answer_get_while_the_node_is_asleep() {
        let node = Node::with_fns(
            node_config(),
            |_| Box::pin(async { Err("asleep".to_string()) }),
            |_| Box::pin(async { false }),
        );
        let (base, state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config("127.0.0.1:1".to_string())],
            vec!["/api/health".to_string()],
        )
        .await;
        // Seed the cache like a previous successful response would.
        state
            .inner
            .cache
            .lock()
            .unwrap()
            .insert("/api/health".to_string(), r#"{"status": "ok"}"#.to_string());

        let client = test_client();
        let response = client
            .get(format!("{base}/api/health"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), r#"{"status": "ok"}"#);

        // Non-cached paths still get the wake failure.
        let response = client
            .get(format!("{base}/api/other"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        // POST is never served from the cache.
        let response = client
            .post(format!("{base}/api/health"))
            .header("host", "app.example")
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn cached_paths_neither_wake_the_node_nor_count_as_activity() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for mode in [WakeMode::Blocking, WakeMode::WakePage] {
            let wakes = Arc::new(AtomicUsize::new(0));
            let counter = wakes.clone();
            let node = Node::with_fns(
                node_config(),
                move |_| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Box::pin(std::future::pending::<Result<(), String>>())
                },
                always_ready,
            );
            let (base, state) = start_trigger(
                mode.clone(),
                node,
                vec![host_config("127.0.0.1:1".to_string())],
                vec!["/api/tags".to_string()],
            )
            .await;
            state
                .inner
                .cache
                .lock()
                .unwrap()
                .insert("/api/tags".to_string(), "default".to_string());

            let response = test_client()
                .get(format!("{base}/api/tags"))
                .header("host", "app.example")
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .expect("the cache answers at once");
            assert_eq!(response.text().await.unwrap(), "default", "{mode:?}");
            // Let a wrongly spawned wake run before counting.
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(wakes.load(Ordering::SeqCst), 0, "{mode:?}");
            assert_eq!(state.inner.node.phase(), Phase::Sleeping, "{mode:?}");
            assert_eq!(state.inner.activity.last_activity("desktop"), None);
        }
    }

    #[tokio::test]
    async fn cached_paths_are_refreshed_from_a_ready_node_only_by_complete_answers() {
        for (upstream_response, status, cached) in [
            ("content-length: 5\r\n\r\nfresh", 200, "fresh"),
            // Cut off mid-body: must not replace the cached answer.
            ("content-length: 9\r\n\r\nfresh", 502, "old"),
        ] {
            let raw: &'static str = format!("HTTP/1.1 200 OK\r\n{upstream_response}").leak();
            let (target, seen) = raw_upstream("\r\n\r\n", raw).await;
            let node = Node::with_fns(node_config(), wake_ok, always_ready);
            node.wake().await.unwrap();
            let (base, state) = start_trigger(
                WakeMode::Blocking,
                node,
                vec![host_config(target)],
                vec!["/api/tags".to_string()],
            )
            .await;
            let cache = || state.inner.cache.lock().unwrap();
            cache().insert("/api/tags".to_string(), "old".to_string());

            let response = test_client()
                .get(format!("{base}/api/tags"))
                .header("host", "app.example")
                .header("accept-encoding", "gzip")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(cache()["/api/tags"], cached);
            assert!(!seen.await.unwrap().contains("accept-encoding"));
        }
    }

    #[tokio::test]
    async fn requests_are_routed_by_host_and_path_prefix() {
        // Two upstreams record the paths they receive.
        let api_seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let web_seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let api_recorder = api_seen.clone();
        let api_server = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let api_recorder = api_recorder.clone();
            async move {
                api_recorder
                    .lock()
                    .unwrap()
                    .push(req.uri().path().to_string());
                "api-target"
            }
        });
        let web_recorder = web_seen.clone();
        let web_server = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let web_recorder = web_recorder.clone();
            async move {
                web_recorder
                    .lock()
                    .unwrap()
                    .push(req.uri().path().to_string());
                "web-target"
            }
        });

        let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(api_listener, api_server).await.unwrap();
        });
        let web_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_addr = web_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(web_listener, web_server).await.unwrap();
        });

        let host = HostRouteConfig {
            hostname: "app.example".to_string(),
            target: web_addr.to_string(),
            path_routes: vec![PathRouteConfig {
                prefix: "/api".to_string(),
                target: api_addr.to_string(),
            }],
        };
        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(WakeMode::Blocking, node, vec![host], vec![]).await;

        let client = test_client();
        let response = client
            .get(format!("{base}/api/v1/items?page=2"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "api-target");

        let response = client
            .get(format!("{base}/"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "web-target");

        assert_eq!(*api_seen.lock().unwrap(), vec!["/api/v1/items".to_string()]);
        assert_eq!(*web_seen.lock().unwrap(), vec!["/".to_string()]);
    }

    #[tokio::test]
    async fn hop_by_hop_and_connection_headers_are_stripped_both_ways() {
        let seen: Arc<Mutex<HeaderMap>> = Arc::new(Mutex::new(HeaderMap::new()));
        let seen_server = seen.clone();
        let upstream = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let seen_server = seen_server.clone();
            async move {
                seen_server.lock().unwrap().clone_from(req.headers());
                ([(HEADER_FOR_TEST, "yes")], "proxied")
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        let client = test_client();
        let response = client
            .get(format!("{base}/x"))
            .header("host", "app.example")
            // Hop-by-hop request headers: must not reach the upstream.
            .header("connection", "keep-alive, x-custom-hop")
            .header("x-custom-hop", "secret")
            .header("keep-alive", "timeout=5")
            .header("proxy-authorization", "Bearer nope")
            // Regular headers: must survive.
            .header("x-app", "kept")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // The response header set by the upstream is relayed back.
        assert_eq!(response.headers()[HEADER_FOR_TEST], "yes");
        assert_eq!(response.text().await.unwrap(), "proxied");

        let received = seen.lock().unwrap().clone();
        for name in HOP_BY_HOP_HEADERS {
            assert!(received.get(name).is_none(), "{name} must be stripped");
        }
        assert!(
            received.get("x-custom-hop").is_none(),
            "Connection-listed header must go"
        );
        assert!(received.get("connection").is_none());
        assert_eq!(
            received.get("x-app"),
            Some(&HeaderValue::from_static("kept"))
        );
    }

    #[tokio::test]
    async fn streaming_response_body_is_fully_relayed_and_counted_active() {
        const CHUNKS: [&str; 3] = ["hello ", "streaming ", "world"];
        let upstream = axum::Router::new().fallback(|| async {
            let stream = futures_util::stream::unfold(0usize, |index| async move {
                if index < CHUNKS.len() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    Some((
                        Ok::<_, std::io::Error>(Bytes::from_static(CHUNKS[index].as_bytes())),
                        index + 1,
                    ))
                } else {
                    None
                }
            });
            (
                StatusCode::OK,
                [(CONTENT_TYPE, "text/plain")],
                axum::body::Body::from_stream(stream),
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        let client = test_client();
        let response = client
            .get(format!("{base}/stream"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // While the stream is still running the request counts as active.
        for _ in 0..50 {
            if state.inner.activity.active_requests("desktop") == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            state.inner.activity.active_requests("desktop"),
            1,
            "the streamed request must count as active while running"
        );
        // The chunks are streamed through, not buffered into one body.
        assert_eq!(response.text().await.unwrap(), "hello streaming world");

        // The streamed body finishes the request: nothing is in flight.
        for _ in 0..50 {
            if state.inner.activity.active_requests("desktop") == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(state.inner.activity.active_requests("desktop"), 0);
    }

    /// A test upstream WebSocket server whose handler runs per connection.
    /// The handler receives the accepted socket and relays/inspects from
    /// there; the server task outlives the handler.
    async fn spawn_ws_upstream<F, Fut>(handler: F) -> std::net::SocketAddr
    where
        F: Fn(tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) -> Fut
            + Send
            + Sync
            + Clone
            + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let Ok(socket) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    handler(socket).await;
                });
            }
        });
        addr
    }

    /// Connect a tungstenite client through the proxy as `Host: app.example`.
    async fn ws_connect(
        base: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        let url = format!("ws://{}/ws", base.strip_prefix("http://").unwrap());
        let mut request = ClientRequestBuilder::new(url.parse().unwrap())
            .into_client_request()
            .unwrap();
        // Present the configured hostname instead of the listener address.
        request.headers_mut().remove("host");
        request
            .headers_mut()
            .insert("host", HeaderValue::from_static("app.example"));
        let (socket, response) = tokio_tungstenite::connect_async(request)
            .await
            .expect("upgrade through the proxy must succeed");
        assert_eq!(response.status(), 101);
        socket
    }

    #[tokio::test]
    async fn aborted_stream_client_lets_the_request_finish() {
        // The upstream streams forever; the client aborts mid-stream. The
        // body stream is dropped (or ends with an error) and the request
        // must not stay active.
        let upstream = axum::Router::new().fallback(|| async {
            let stream = futures_util::stream::unfold((), |_| async {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                Some((Ok::<_, std::io::Error>(Bytes::from_static(b"data")), ()))
            });
            (
                StatusCode::OK,
                [(CONTENT_TYPE, "text/plain")],
                axum::body::Body::from_stream(stream),
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        let client = test_client();
        let mut response = client
            .get(format!("{base}/stream"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // Wait until the first chunk proves the request is active...
        let _ = response.chunk().await.unwrap();
        // ...then drop the response without reading it to the end.
        drop(response);
        for _ in 0..50 {
            if state.inner.activity.active_requests("desktop") == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            state.inner.activity.active_requests("desktop"),
            0,
            "an aborted stream must finish the request"
        );
    }

    #[tokio::test]
    async fn upstream_error_mid_stream_finishes_the_request() {
        // The upstream announces a 100-byte body, sends fewer bytes and
        // closes: the connection ends mid-message. The proxied stream ends
        // with an error instead of a clean end; the request must not stay
        // active. The node answered the connection, so a mid-stream error
        // must not mark it asleep either.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    // Read until the end of the request header block.
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let read = stream.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..read]);
                        if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    // A content-length that the body does not fill: the
                    // connection ends mid-message, so the proxied stream
                    // yields an error instead of a clean end.
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\ncontent-type: text/plain\r\n\r\nshort",
                        )
                        .await;
                    let _ = stream.flush().await;
                    drop(stream);
                });
            }
        });

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;
        // The node is up before the request: the mid-stream error below
        // must not pull it back to Sleeping.
        state.inner.node.wake().await.unwrap();
        assert_eq!(state.inner.node.phase(), Phase::Ready);

        let client = test_client();
        let mut response = client
            .get(format!("{base}/stream"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.chunk().await;
        let body = response.text().await;
        // The truncated body may cut short or error; either way the request
        // must finish.
        drop(body);
        for _ in 0..50 {
            if state.inner.activity.active_requests("desktop") == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            state.inner.activity.active_requests("desktop"),
            0,
            "an upstream reset mid-stream must finish the request"
        );
        assert_eq!(
            state.inner.node.phase(),
            Phase::Ready,
            "a mid-stream upstream error must not mark the node asleep"
        );
    }

    #[tokio::test]
    async fn connect_error_still_marks_the_node_asleep() {
        // The mirror of the mid-stream test: nothing listens upstream, so
        // the request fails at *connect* time. That is the one failure that
        // proves the node went away and must mark it asleep.
        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config("127.0.0.1:1".to_string())],
            vec![],
        )
        .await;
        // The node is up before the request.
        state.inner.node.wake().await.unwrap();
        assert_eq!(state.inner.node.phase(), Phase::Ready);

        let client = test_client();
        let response = client
            .get(format!("{base}/anything"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            state.inner.node.phase(),
            Phase::Sleeping,
            "a connect error must mark the node asleep"
        );
    }

    #[tokio::test]
    async fn dropped_handler_future_finishes_the_request() {
        // The upstream accepts the TCP connection but never answers, so the
        // handler parks on the upstream request. Aborting the handler task
        // drops its future — the guard must finish the request through its
        // Drop (the same mechanism covers an abandoned WebSocket upgrade,
        // whose guard rides along in the upgrade closure).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // Accept and hold every connection open without answering.
            let mut held = Vec::new();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                held.push(stream);
            }
            drop(held);
        });

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (_base, state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        let request = Request::builder()
            .method(Method::GET)
            .uri("/slow")
            .header("host", "app.example")
            .body(axum::body::Body::empty())
            .unwrap();
        let state = state.clone();
        let target = addr.to_string();
        let guard_activity = state.inner.activity.clone();
        let check_activity = state.inner.activity.clone();
        let task = tokio::spawn(async move {
            let mut guard = Some(ActivityGuard::new(guard_activity, "desktop"));
            proxy_http(&state, &target, request, "/slow", &mut guard).await
        });
        // Wait until the task is parked on the upstream request.
        for _ in 0..100 {
            if check_activity.active_requests("desktop") == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            check_activity.active_requests("desktop"),
            1,
            "the in-flight request must count as active"
        );
        // Abandon the handler: the future (and its guard) is dropped.
        task.abort();
        let _ = task.await;
        for _ in 0..50 {
            if check_activity.active_requests("desktop") == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            check_activity.active_requests("desktop"),
            0,
            "a dropped handler future must finish the request"
        );
    }

    #[tokio::test]
    async fn large_streamed_upload_is_relaid_intact() {
        // A 12 MiB upload (over any buffer) streams to the upstream and
        // arrives byte-identical.
        let payload: Vec<u8> = (0..12 * 1024 * 1024)
            .map(|index| (index % 251) as u8)
            .collect();
        let expected = payload.clone();
        let received: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let received_server = received.clone();
        let upstream = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let received_server = received_server.clone();
            async move {
                let body = axum::body::to_bytes(req.into_body(), 32 * 1024 * 1024)
                    .await
                    .unwrap();
                *received_server.lock().unwrap() = Some(body.to_vec());
                "upload-ok"
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        let client = test_client();
        let response = client
            .post(format!("{base}/upload"))
            .header("host", "app.example")
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "upload-ok");
        assert_eq!(
            *received.lock().unwrap(),
            Some(expected),
            "the upstream must receive the whole body, byte-identical"
        );
    }

    #[tokio::test]
    async fn response_connection_tokens_are_stripped() {
        // The upstream names x-secret in its Connection header: the header
        // is hop-by-hop and must not reach the client.
        let upstream = axum::Router::new().fallback(|| async {
            (
                [
                    ("connection", "x-secret"),
                    ("x-secret", "hidden"),
                    (HEADER_FOR_TEST, "kept"),
                ],
                "ok",
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        let client = test_client();
        let response = client
            .get(format!("{base}/x"))
            .header("host", "app.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers().clone();
        assert!(
            headers.get("x-secret").is_none(),
            "Connection-listed response header must go: {headers:?}"
        );
        assert_eq!(headers[HEADER_FOR_TEST], "kept");
    }

    #[tokio::test]
    async fn absolute_form_target_is_proxied_by_path_and_query_only() {
        // Some clients send an absolute-form request target (the full URL).
        // The upstream URL is built from the path and query only, so the
        // request lands on the configured target with the right path+query
        // and the target's own scheme/authority never leaks upstream.
        let upstream = axum::Router::new().fallback(|req: axum::extract::Request| async move {
            req.uri()
                .path_and_query()
                .map(|p| p.as_str())
                .unwrap_or("/")
                .to_string()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (_base, state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        // Absolute-form request target: only the path and query may reach the
        // upstream, never the `elsewhere.invalid` authority.
        let request = Request::builder()
            .method(Method::GET)
            .uri("http://elsewhere.invalid/real/path?q=1")
            .header("host", "app.example")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = handle(State(state), request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(body, "/real/path?q=1");
    }

    /// A one-request upstream that records the raw request up to `until` and
    /// answers with `response`, so tests see the exact framing.
    async fn raw_upstream(
        until: &'static str,
        response: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut seen = String::new();
            while !seen.ends_with(until) {
                let mut buf = [0u8; 1024];
                let read = stream.read(&mut buf).await.unwrap();
                assert!(read > 0, "connection ended early: {seen:?}");
                seen.push_str(std::str::from_utf8(&buf[..read]).unwrap());
            }
            stream.write_all(response.as_bytes()).await.unwrap();
            seen
        });
        (addr, seen)
    }

    /// Send raw request bytes through a trigger for `target`; returns the raw
    /// response (the request must ask for `Connection: close`).
    async fn raw_exchange(target: String, request: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) =
            start_trigger(WakeMode::Blocking, node, vec![host_config(target)], vec![]).await;
        let mut stream = tokio::net::TcpStream::connect(base.strip_prefix("http://").unwrap())
            .await
            .unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            stream.read_to_string(&mut response),
        )
        .await
        .expect("the response must end")
        .unwrap();
        response
    }

    #[tokio::test]
    async fn request_framing_is_forwarded_with_exactly_one_length() {
        const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
        const CHUNKED: &str = "8\r\npayload!\r\n0\r\n\r\n";
        // (method, client framing, body, expected header or none)
        for (method, framing, body, expected) in [
            ("POST", "content-length: 8", "payload!", "content-length: 8"),
            // Naming the length as hop-by-hop must not unframe the body.
            (
                "POST",
                "content-length: 8\r\nconnection: content-length",
                "payload!",
                "content-length: 8",
            ),
            (
                "POST",
                "transfer-encoding: chunked",
                CHUNKED,
                "transfer-encoding: chunked",
            ),
            (
                "GET",
                "transfer-encoding: chunked",
                CHUNKED,
                "transfer-encoding: chunked",
            ),
            // Smuggling attempt: both headers, disagreeing on the length.
            (
                "POST",
                "content-length: 3\r\ntransfer-encoding: chunked",
                CHUNKED,
                "transfer-encoding: chunked",
            ),
            ("POST", "content-length: 0", "", "content-length: 0"),
            ("GET", "x-app: 1", "", ""),
        ] {
            let until = if body.is_empty() { "\r\n\r\n" } else { body };
            let (target, seen) = raw_upstream(until, OK).await;
            let request = format!(
                "{method} /x HTTP/1.1\r\nhost: app.example\r\nconnection: close\r\n{framing}\r\n\r\n{body}"
            );
            let response = raw_exchange(target, &request).await;
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            let seen = seen.await.unwrap().to_ascii_lowercase();
            let (head, seen_body) = seen.split_once("\r\n\r\n").unwrap();
            let lengths: Vec<&str> = head
                .lines()
                .filter(|line| {
                    line.starts_with("content-length") || line.starts_with("transfer-encoding")
                })
                .collect();
            assert_eq!(lengths.join(","), expected, "{method} {framing:?}: {head}");
            assert_eq!(seen_body, body);
        }
    }

    #[tokio::test]
    async fn response_content_length_is_kept_when_it_describes_the_body() {
        for (method, upstream_response, length, body) in [
            ("GET", "200 OK\r\ncontent-length: 5\r\n\r\nhello", Some("5"), "hello"),
            ("HEAD", "200 OK\r\ncontent-length: 5\r\n\r\n", Some("5"), ""),
            ("GET", "304 Not Modified\r\ncontent-length: 5\r\n\r\n", Some("5"), ""),
            // Transfer-Encoding wins; the bogus length must not get through.
            (
                "GET",
                "200 OK\r\ncontent-length: 2\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                None,
                "5\r\nhello\r\n0\r\n\r\n",
            ),
        ] {
            let raw: &'static str = format!("HTTP/1.1 {upstream_response}").leak();
            let (target, _seen) = raw_upstream("\r\n\r\n", raw).await;
            let request =
                format!("{method} /x HTTP/1.1\r\nhost: app.example\r\nconnection: close\r\n\r\n");
            let response = raw_exchange(target, &request).await;
            let (head, seen_body) = response.split_once("\r\n\r\n").unwrap();
            let seen_length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "));
            assert_eq!(seen_length, length, "{method} {upstream_response:?}: {head}");
            assert_eq!(seen_body, body);
        }
    }

    #[tokio::test]
    async fn upload_over_100_mib_is_streamed() {
        // The client holds back everything after the first chunk until the
        // upstream has seen it: a buffering proxy would never get there.
        const CHUNK: usize = 1024 * 1024;
        const CHUNKS: usize = 101;
        let first_seen = Arc::new(tokio::sync::Notify::new());
        let notify = first_seen.clone();
        let upstream = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let notify = notify.clone();
            async move {
                let mut body = req.into_body().into_data_stream();
                let mut total = 0;
                while let Some(chunk) = body.next().await {
                    total += chunk.unwrap().len();
                    notify.notify_one();
                }
                total.to_string()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        let body = futures_util::stream::unfold(0, move |index| {
            let first_seen = first_seen.clone();
            async move {
                if index == 1 {
                    first_seen.notified().await;
                }
                (index < CHUNKS).then(|| (Ok::<_, std::io::Error>(vec![0u8; CHUNK]), index + 1))
            }
        });
        let request = test_client()
            .post(format!("{base}/upload"))
            .header("host", "app.example")
            .header("content-length", (CHUNK * CHUNKS).to_string())
            .body(reqwest::Body::wrap_stream(body))
            .send();
        let response = tokio::time::timeout(Duration::from_secs(60), request)
            .await
            .expect("the body must be streamed, not buffered")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), (CHUNK * CHUNKS).to_string());
    }

    #[tokio::test]
    async fn websocket_relay_round_trips_text_and_binary() {
        // Upstream WebSocket server: echo every message with a prefix.
        let addr = spawn_ws_upstream(|mut socket| async move {
            use tokio_tungstenite::tungstenite::Message;
            while let Ok(Some(Ok(message))) =
                tokio::time::timeout(std::time::Duration::from_secs(5), socket.next()).await
            {
                match message {
                    Message::Text(text) => {
                        let _ = socket
                            .send(Message::Text(format!("echo:{text}").into()))
                            .await;
                    }
                    Message::Binary(data) => {
                        let mut out = vec![0xffu8];
                        out.extend_from_slice(&data);
                        let _ = socket.send(Message::Binary(out.into())).await;
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        })
        .await;

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        let mut client_socket = ws_connect(&base).await;

        use tokio_tungstenite::tungstenite::Message;
        client_socket
            .send(Message::Text("ping".into()))
            .await
            .unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), client_socket.next())
            .await
            .expect("reply in time")
            .expect("socket alive")
            .expect("no error");
        match reply {
            Message::Text(text) => assert_eq!(text.as_str(), "echo:ping"),
            other => panic!("expected text, got {other:?}"),
        }

        client_socket
            .send(Message::Binary(vec![1, 2, 3].into()))
            .await
            .unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), client_socket.next())
            .await
            .expect("reply in time")
            .expect("socket alive")
            .expect("no error");
        match reply {
            Message::Binary(data) => assert_eq!(data.to_vec(), vec![0xffu8, 1, 2, 3]),
            other => panic!("expected binary, got {other:?}"),
        }

        let _ = client_socket.close(None).await;
    }

    #[tokio::test]
    async fn websocket_ping_does_not_end_the_relay_and_text_still_works() {
        // The upstream stays silent except for a ping; the relay must keep
        // the connection open, and a text message after the ping must still
        // travel both ways.
        let addr = spawn_ws_upstream(|mut socket| async move {
            use tokio_tungstenite::tungstenite::Message;
            let _ = socket.send(Message::Ping(vec![7u8].into())).await;
            // Wait for the first text message (the pong answering the ping
            // arrives first), reply, then hold until the client goes away.
            while let Some(Ok(msg)) = socket.next().await {
                if let Message::Text(_) = msg {
                    let _ = socket.send(Message::Text("after-ping".into())).await;
                    break;
                }
            }
            while socket.next().await.is_some() {}
        })
        .await;

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        let mut client_socket = ws_connect(&base).await;
        use tokio_tungstenite::tungstenite::Message;

        // The upstream ping must arrive (not kill the connection).
        let ping = tokio::time::timeout(std::time::Duration::from_secs(5), client_socket.next())
            .await
            .expect("ping must arrive in time")
            .expect("socket alive")
            .expect("no error");
        assert!(matches!(ping, Message::Ping(_)), "got {ping:?}");

        // A text message after the ping round-trips: the relay is alive.
        client_socket
            .send(Message::Text("still-here".into()))
            .await
            .unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), client_socket.next())
            .await
            .expect("reply in time")
            .expect("socket alive")
            .expect("no error");
        match reply {
            Message::Text(text) => assert_eq!(text.as_str(), "after-ping"),
            other => panic!("expected text, got {other:?}"),
        }

        let _ = client_socket.close(None).await;
    }

    #[tokio::test]
    async fn websocket_close_code_and_reason_reach_the_other_side() {
        // The client closes with a custom code and reason; the upstream must
        // see the same code and reason.
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;
        use tokio_tungstenite::tungstenite::Message;

        let seen: Arc<Mutex<Option<(u16, String)>>> = Arc::new(Mutex::new(None));
        let seen_upstream = seen.clone();
        let addr = spawn_ws_upstream(move |mut socket| {
            let seen_upstream = seen_upstream.clone();
            async move {
                if let Some(Ok(Message::Close(Some(frame)))) = socket.next().await {
                    *seen_upstream.lock().unwrap() =
                        Some((frame.code.into(), frame.reason.to_string()));
                }
            }
        })
        .await;

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        let mut client_socket = ws_connect(&base).await;
        client_socket
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::from(4001u16),
                reason: "bye".into(),
            })))
            .await
            .unwrap();
        // Let the close travel upstream.
        for _ in 0..100 {
            if seen.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            *seen.lock().unwrap(),
            Some((4001u16, "bye".to_string())),
            "close code and reason must be relayed"
        );
    }

    #[tokio::test]
    async fn websocket_subprotocol_negotiation_is_relayed() {
        // Upstream picks the first subprotocol the client offered.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
                    let callback = |request: &Request, response: Response| {
                        let mut response = response;
                        if let Some(value) = request
                            .headers()
                            .get("sec-websocket-protocol")
                            .and_then(|value| value.to_str().ok())
                        {
                            if let Some(first) = value
                                .split(',')
                                .next()
                                .map(|protocol| protocol.trim())
                                .filter(|protocol| !protocol.is_empty())
                            {
                                if let Ok(header) = first.parse() {
                                    response
                                        .headers_mut()
                                        .insert("sec-websocket-protocol", header);
                                }
                            }
                        }
                        Ok(response)
                    };
                    let Ok(mut socket) =
                        tokio_tungstenite::accept_hdr_async(stream, callback).await
                    else {
                        return;
                    };
                    // Hold the connection until the client goes away.
                    while socket.next().await.is_some() {}
                });
            }
        });

        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config(addr.to_string())],
            vec![],
        )
        .await;

        // The client offers two subprotocols; the upstream's choice is what
        // the client sees in the upgrade response.
        let url = format!("ws://{}/ws", base.strip_prefix("http://").unwrap());
        let mut request = ClientRequestBuilder::new(url.parse().unwrap())
            .with_sub_protocol("chat")
            .with_sub_protocol("chat-v2")
            .into_client_request()
            .unwrap();
        // Present the configured hostname instead of the listener address.
        request.headers_mut().remove("host");
        request
            .headers_mut()
            .insert("host", HeaderValue::from_static("app.example"));
        let (_client_socket, response) = tokio_tungstenite::connect_async(request)
            .await
            .expect("upgrade through the proxy must succeed");
        assert_eq!(response.status(), 101);
        assert_eq!(
            response.headers().get("sec-websocket-protocol"),
            Some(&HeaderValue::from_static("chat"))
        );
    }

    #[tokio::test]
    async fn websocket_to_a_dead_upstream_is_a_502_not_a_broken_upgrade() {
        let node = Node::with_fns(node_config(), wake_ok, always_ready);
        let (base, _state) = start_trigger(
            WakeMode::Blocking,
            node,
            vec![host_config("127.0.0.1:1".to_string())],
            vec![],
        )
        .await;
        // A WebSocket handshake to a dead upstream must answer 502, not
        // finalize the upgrade.
        let url = format!("ws://{}/ws", base.strip_prefix("http://").unwrap());
        let result = tokio_tungstenite::connect_async(&url).await;
        assert!(result.is_err(), "upgrade must not be finalized: {result:?}");
    }
}
