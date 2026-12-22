//! Versioned configuration (`apiVersion: wol-proxy.io/v1alpha1`) with validation.
//!
//! The configuration is fully generic: node names, IPs, MAC addresses, wake
//! endpoints and timeouts all come from the file; nothing environment-specific
//! is hard-coded.

use std::collections::{BTreeMap, HashSet};
use std::net::Ipv4Addr;
use std::path::Path;

use serde::Deserialize;

use crate::cluster::PodRule;
use crate::power_guard::SshPowerGuard;
use crate::wake_page::WakePage;
use crate::workspace::AdmissionSettings;

pub const API_VERSION: &str = "wol-proxy.io/v1alpha1";
pub const DEFAULT_ADMIN_LISTEN: &str = "0.0.0.0:9109";
pub const DEFAULT_WAKE_TIMEOUT_SECONDS: u64 = 120;
pub const DEFAULT_READY_POLL_SECONDS: u64 = 3;
/// The `maxBufferBytes` cap: one listener must not be able to buffer an
/// unbounded amount per connection.
pub const MAX_BUFFER_BYTES_CAP: usize = 1024 * 1024;

/// The whole configuration file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(rename = "apiVersion")]
    pub api_version: String,
    #[serde(default)]
    pub admin: Option<AdminConfig>,
    #[serde(default)]
    pub agent: Option<AgentConfig>,
    #[serde(default)]
    pub nodes: Vec<NodeConfig>,
    #[serde(default)]
    pub triggers: Vec<TriggerConfig>,
    #[serde(default)]
    pub shutdown: Option<ShutdownConfig>,
    /// Lease-based leader election (stage 4): when absent every replica is
    /// the leader (no coordinator gating).
    #[serde(rename = "leaderElection", default)]
    pub leader_election: Option<LeaderElectionConfig>,
    /// The ConfigMap interlock (stage 4): when absent the session gate is
    /// the stage-3 in-memory `AlwaysAllowGate`.
    #[serde(default)]
    pub interlock: Option<InterlockConfig>,
    /// The Dark Factory admission webhook (stage 5): its pods start once all
    /// of its nodes are awake.
    #[serde(default)]
    pub admission: Option<AdmissionSettings>,
}

/// Lease-based leader election: one replica holds the coordination Lease and
/// runs the sleep coordinator. The identity is the `POD_NAME`
/// environment variable, the namespace the `POD_NAMESPACE` one.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeaderElectionConfig {
    /// The coordination Lease name.
    #[serde(default = "default_lease_name")]
    pub lease_name: String,
    /// How long a held Lease stays valid without a renew.
    #[serde(default = "default_lease_duration_seconds")]
    pub lease_duration_seconds: u64,
    /// How often the leader renews its Lease.
    #[serde(default = "default_renew_interval_seconds")]
    pub renew_interval_seconds: u64,
    /// How often a non-leader retries the acquisition.
    #[serde(default = "default_retry_period_seconds")]
    pub retry_period_seconds: u64,
}

fn default_lease_name() -> String {
    crate::leader::DEFAULT_LEASE_NAME.to_string()
}

fn default_lease_duration_seconds() -> u64 {
    crate::leader::DEFAULT_LEASE_DURATION.as_secs()
}

fn default_renew_interval_seconds() -> u64 {
    crate::leader::DEFAULT_RENEW_INTERVAL.as_secs()
}

fn default_retry_period_seconds() -> u64 {
    crate::leader::DEFAULT_RETRY_PERIOD.as_secs()
}

/// The ConfigMap interlock: every replica writes its activity entry
/// (`activity.<POD_NAME>`) into the shared ConfigMap; the session gate counts
/// through it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InterlockConfig {
    /// The shared ConfigMap name.
    #[serde(default = "default_interlock_configmap_name")]
    pub configmap_name: String,
    /// How often a replica refreshes the heartbeat of its entry.
    #[serde(default = "default_heartbeat_interval_seconds")]
    pub heartbeat_interval_seconds: u64,
    /// How long an entry counts: readers ignore entries older than this.
    #[serde(default = "default_entry_ttl_seconds")]
    pub entry_ttl_seconds: u64,
}

fn default_interlock_configmap_name() -> String {
    crate::interlock::DEFAULT_CONFIGMAP_NAME.to_string()
}

fn default_heartbeat_interval_seconds() -> u64 {
    crate::interlock::DEFAULT_HEARTBEAT_INTERVAL.as_secs()
}

fn default_entry_ttl_seconds() -> u64 {
    crate::interlock::DEFAULT_ENTRY_TTL.as_secs()
}

/// Process shutdown behaviour (stage 3: the graceful drain of TCP trigger
/// sessions after SIGTERM).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShutdownConfig {
    /// Seconds existing TCP trigger sessions may keep running after the
    /// listener stopped accepting.
    #[serde(rename = "drainTimeoutSeconds", default = "default_drain_timeout")]
    pub drain_timeout_seconds: u64,
}

pub const DEFAULT_DRAIN_TIMEOUT_SECONDS: u64 = 30;

fn default_drain_timeout() -> u64 {
    DEFAULT_DRAIN_TIMEOUT_SECONDS
}

/// Admin endpoints: `/healthz`, `/readyz`, `/metrics`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminConfig {
    #[serde(default = "default_admin_listen")]
    pub listen: String,
}

fn default_admin_listen() -> String {
    DEFAULT_ADMIN_LISTEN.to_string()
}

/// Wake-agent endpoints. The `agent` subcommand binds `listen` and serves
/// `POST /v1/wake`; `urls` lists the agents the `wol-agent` wake method calls.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    /// Bind address, `host:port`. Required — the agent never binds an
    /// implicit `0.0.0.0`; write the bind address explicitly.
    pub listen: String,
    /// Bearer token for `POST /v1/wake`; mutually required with `tokenFile`.
    #[serde(default)]
    pub token: Option<String>,
    /// Path to a file holding the bearer token (preferred in Kubernetes).
    #[serde(rename = "tokenFile", default)]
    pub token_file: Option<String>,
    /// Broadcast address the agent uses when a wake request does not carry one.
    #[serde(rename = "defaultBroadcast", default)]
    pub default_broadcast: Option<String>,
    /// Agent base URLs the `wol-agent` wake method tries, in order.
    #[serde(default)]
    pub urls: Vec<String>,
}

/// One wakeable machine.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// Unique name used in logs, metrics and the wake API.
    pub name: String,
    /// Wake-on-LAN MAC address of the machine's NIC.
    pub mac: String,
    /// Directed broadcast address for the magic packet (IPv4).
    #[serde(default)]
    pub broadcast: Option<String>,
    /// Kubernetes node whose Ready condition gates the `kubernetesNodeReady`
    /// readiness check.
    #[serde(rename = "kubernetesNode", default)]
    pub kubernetes_node: Option<String>,
    /// Wake methods tried in order until one succeeds.
    #[serde(default)]
    pub wake: Vec<WakeMethod>,
    /// Readiness checks run after the wake packet was sent.
    #[serde(default)]
    pub ready: Option<ReadyConfig>,
    #[serde(rename = "wakeTimeoutSeconds", default = "default_wake_timeout")]
    pub wake_timeout_seconds: u64,
    #[serde(rename = "readyPollSeconds", default = "default_ready_poll")]
    pub ready_poll_seconds: u64,
    /// Let the leader suspend the node when it is idle (absent: never).
    #[serde(default)]
    pub sleep: Option<SleepConfig>,
}

/// How the leader suspends an idle node: over SSH through the power guard that
/// is installed on the host.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SleepConfig {
    /// Minutes without sessions, requests or pod demand before the suspend.
    pub idle_after_minutes: u64,
    /// SSH destination of the power guard.
    pub host: String,
    pub user: String,
    pub key_path: String,
    /// known_hosts file; host keys are always verified strictly.
    pub known_hosts: String,
}

impl SleepConfig {
    pub fn power_guard(&self) -> Result<SshPowerGuard, String> {
        SshPowerGuard::new(
            self.host.clone(),
            self.user.clone(),
            self.key_path.clone(),
            self.known_hosts.clone(),
        )
    }
}

fn default_wake_timeout() -> u64 {
    DEFAULT_WAKE_TIMEOUT_SECONDS
}

fn default_ready_poll() -> u64 {
    DEFAULT_READY_POLL_SECONDS
}

/// Readiness checks; a node counts as ready when all configured checks pass.
/// With no checks configured the node is ready as soon as the wake packet was
/// sent (there is nothing to probe).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyConfig {
    /// TCP probe target, e.g. `192.0.2.20:22`.
    #[serde(default)]
    pub tcp: Option<String>,
    /// Require the Kubernetes Node condition `Ready`.
    #[serde(rename = "kubernetesNodeReady", default)]
    pub kubernetes_node_ready: Option<bool>,
}

/// One trigger entry: a listener, or a rule for the pods that need a node.
/// Exactly one of the trigger kinds is set.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerConfig {
    #[serde(default)]
    pub http: Option<HttpTriggerConfig>,
    #[serde(default)]
    pub tcp: Option<TcpTriggerConfig>,
    #[serde(default)]
    pub pods: Option<PodRule>,
}

/// A raw-TCP wake-on-connect listener (used for SSH, but protocol-agnostic;
/// port of `SshTargetListener` from `wol_proxy/ssh.py`). Every accepted
/// connection wakes the configured node, waits until the target is reachable
/// and then pipes bytes in both directions.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TcpTriggerConfig {
    /// Bind address, `host:port`. Required and unique across all listeners.
    pub listen: String,
    /// Target to proxy to once the node is up, `host:port`.
    pub target: String,
    /// Name of the `nodes` entry this listener wakes.
    pub node: String,
    /// Timeout of the probe connection in seconds.
    #[serde(rename = "probeTimeoutSeconds", default = "default_probe_timeout")]
    pub probe_timeout_seconds: u64,
    /// Seconds to wait for the node before the connection is rejected.
    #[serde(rename = "wakeTimeoutSeconds", default = "default_tcp_wake_timeout")]
    pub wake_timeout_seconds: u64,
    /// Minutes of byte silence after which a session releases its claim but
    /// stays connected.
    #[serde(
        rename = "idleTimeoutMinutes",
        default = "default_idle_timeout_minutes"
    )]
    pub idle_timeout_minutes: u64,
    /// Client bytes buffered while the node wakes; beyond this TCP
    /// backpressure applies. Bounded so one listener cannot buffer an
    /// unbounded amount per connection.
    #[serde(rename = "maxBufferBytes", default = "default_max_buffer_bytes")]
    pub max_buffer_bytes: usize,
    /// Maximum live sessions of this listener; beyond it a connection is
    /// rejected with the banner (or the configured replacement).
    #[serde(rename = "maxSessions", default = "default_max_sessions")]
    pub max_sessions: usize,
    /// Seconds the flush of the bytes buffered during the wake may take
    /// before the session ends (a target that never reads them).
    #[serde(rename = "flushTimeoutSeconds", default = "default_flush_timeout")]
    pub flush_timeout_seconds: u64,
    /// Seconds one gate call (acquire, release, reconcile) may take before
    /// it counts as unavailable.
    #[serde(rename = "gateTimeoutSeconds", default = "default_gate_timeout")]
    pub gate_timeout_seconds: u64,
    /// Seconds between gate reconciles by the idle watcher; the gate is
    /// also reconciled once at shutdown.
    #[serde(
        rename = "reconcileIntervalSeconds",
        default = "default_reconcile_interval"
    )]
    pub reconcile_interval_seconds: u64,
    /// Text written to the client when the connection is rejected.
    #[serde(rename = "rejectBanner", default)]
    pub reject_banner: Option<String>,
}

fn default_probe_timeout() -> u64 {
    2
}

fn default_tcp_wake_timeout() -> u64 {
    300
}

fn default_idle_timeout_minutes() -> u64 {
    30
}

fn default_max_buffer_bytes() -> usize {
    65536
}

fn default_max_sessions() -> usize {
    256
}

fn default_flush_timeout() -> u64 {
    10
}

pub fn default_gate_timeout() -> u64 {
    10
}

fn default_reconcile_interval() -> u64 {
    60
}

/// An HTTP listener that wakes a node on demand and reverse-proxies requests
/// to it (port of `NodeGroupProxy` from `wol_proxy/proxy.py`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpTriggerConfig {
    /// Bind address, `host:port`. Required — like the agent, the listener
    /// never binds an implicit `0.0.0.0`.
    pub listen: String,
    /// Name of the `nodes` entry this listener wakes.
    pub node: String,
    /// What a request gets while the node is asleep.
    #[serde(rename = "wakeMode", default)]
    pub wake_mode: WakeMode,
    /// Hostname-to-upstream routing entries; at least one is required.
    pub hosts: Vec<HostRouteConfig>,
    /// GET paths served from the last successful upstream response while the
    /// node is asleep.
    #[serde(rename = "cachedPaths", default)]
    pub cached_paths: Vec<String>,
    /// Initial values for cached paths (JSON strings).
    #[serde(rename = "cachedPathDefaults", default)]
    pub cached_path_defaults: BTreeMap<String, String>,
    /// Wake-page strings for `wakeMode: wakePage`.
    #[serde(rename = "wakePage", default)]
    pub wake_page: WakePage,
}

/// What happens when a request arrives while the node is asleep.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum WakeMode {
    /// The request blocks until the node is ready (or the wake times out).
    #[default]
    Blocking,
    /// GET requests get the wake-up page (which polls `/wol-proxy/status`);
    /// other requests get `503` with `Retry-After: 5`.
    WakePage,
}

/// The `hostname` that matches every host no other entry matches.
pub const CATCH_ALL_HOST: &str = "*";

/// One hostname routed to an upstream target.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostRouteConfig {
    /// Hostname matched against the request `Host` header (port stripped), or
    /// [`CATCH_ALL_HOST`].
    pub hostname: String,
    /// Upstream target, `host:port`.
    pub target: String,
    /// Path-prefix overrides: a request whose path starts with `prefix`
    /// goes to this target instead. First match wins.
    #[serde(rename = "pathRoutes", default)]
    pub path_routes: Vec<PathRouteConfig>,
}

/// Route one path prefix to another target.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathRouteConfig {
    /// Path prefix, e.g. `/api`. Must start with `/`.
    pub prefix: String,
    /// Upstream target, `host:port`.
    pub target: String,
}

impl HostRouteConfig {
    /// Resolve the upstream target for a request path: the first matching
    /// path route, otherwise the host's own target.
    pub fn resolve_target(&self, path: &str) -> &str {
        self.path_routes
            .iter()
            .find(|route| path.starts_with(route.prefix.as_str()))
            .map_or(self.target.as_str(), |route| route.target.as_str())
    }
}

/// One way to send the wake signal; tried in configured order.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case")]
pub enum WakeMethod {
    /// Send the magic packet as UDP from this process to `<broadcast>:9`.
    WolUdp,
    /// HTTPS/HTTP call to a `wol-proxy agent` with a bearer token.
    WolAgent,
    /// `ssh <host> wakeonlan -i <broadcast> <mac>` with strict host keys.
    SshRelay {
        host: String,
        user: String,
        #[serde(rename = "keyPath", default)]
        key_path: Option<String>,
        /// known_hosts file; host keys are always verified strictly.
        #[serde(rename = "knownHosts")]
        known_hosts: String,
        #[serde(rename = "connectTimeoutSeconds", default = "default_connect_timeout")]
        connect_timeout_seconds: u64,
    },
}

fn default_connect_timeout() -> u64 {
    10
}

impl WakeMethod {
    /// Stable lowercase name used in logs and metrics.
    pub fn name(&self) -> &'static str {
        match self {
            WakeMethod::WolUdp => "wol-udp",
            WakeMethod::WolAgent => "wol-agent",
            WakeMethod::SshRelay { .. } => "ssh-relay",
        }
    }
}

/// A `host:port` endpoint from the configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenAddr {
    pub host: String,
    pub port: u16,
}

impl std::fmt::Display for ListenAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// Parse `host:port`, `[v6]:port` or `:port` (binds all interfaces).
pub fn parse_listen_addr(value: &str, what: &str) -> Result<ListenAddr, String> {
    let (host, port) = split_host_port(value)?;
    if port == 0 {
        return Err(format!("{what} {value}: port must be between 1 and 65535"));
    }
    let host = if host.is_empty() {
        "0.0.0.0".to_string()
    } else {
        unbracket(host)
    };
    if host.chars().any(char::is_whitespace) {
        return Err(format!("{what} {value}: host must not contain spaces"));
    }
    Ok(ListenAddr { host, port })
}

/// Parse `host:port` where the host is required (probe targets, agent URLs).
pub fn parse_target_addr(value: &str, what: &str) -> Result<ListenAddr, String> {
    let (host, port) = split_host_port(value)?;
    if host.is_empty() {
        return Err(format!("{what} {value}: host must not be empty"));
    }
    if port == 0 {
        return Err(format!("{what} {value}: port must be between 1 and 65535"));
    }
    Ok(ListenAddr {
        host: unbracket(host),
        port,
    })
}

fn split_host_port(value: &str) -> Result<(&str, u16), String> {
    let (host, port) = match value.rsplit_once(':') {
        Some(parts) => parts,
        None => return Err(format!("missing port in {value:?} (expected host:port)")),
    };
    let port: u16 = port.parse().map_err(|_| {
        format!("invalid port in {value:?} (expected a number between 1 and 65535)")
    })?;
    Ok((host, port))
}

fn unbracket(host: &str) -> String {
    host.strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host)
        .to_string()
}

/// Parse a MAC address in `aa:bb:cc:dd:ee:ff` or `aa-bb-cc-dd-ee-ff` form.
pub fn parse_mac(value: &str) -> Option<[u8; 6]> {
    let hex: String = value.chars().filter(|c| *c != ':' && *c != '-').collect();
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut mac = [0u8; 6];
    for (index, byte) in mac.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(mac)
}

/// Canonical lowercase colon form of a MAC address.
pub fn format_mac(mac: &[u8; 6]) -> String {
    mac.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn normalize_mac(value: &str) -> Option<String> {
    parse_mac(value).map(|mac| format_mac(&mac))
}

fn parse_ipv4(value: &str) -> Option<Ipv4Addr> {
    value.parse().ok()
}

/// Resolve the agent bearer token from `token` or `tokenFile`. I/O and
/// empty-file problems are reported with the file path, never swallowed.
pub fn resolve_agent_token(agent: &AgentConfig) -> Result<Option<String>, String> {
    if let Some(token) = agent
        .token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        return Ok(Some(token.to_string()));
    }
    if let Some(path) = &agent.token_file {
        let content = std::fs::read_to_string(path)
            .map_err(|err| format!("agent tokenFile {path}: {err}"))?;
        let token = content.trim();
        if token.is_empty() {
            return Err(format!("agent tokenFile {path} is empty"));
        }
        return Ok(Some(token.to_string()));
    }
    Ok(None)
}

/// Safety check for an ssh destination user or host: only `[A-Za-z0-9._:-]`
/// characters and no leading `-`, so a configured value can never be
/// interpreted as an ssh option.
pub fn validate_ssh_ident(value: &str, what: &str) -> Result<(), String> {
    if value.is_empty()
        || value.starts_with('-')
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
    {
        return Err(format!(
            "{what} {value:?} must not be empty, must not start with '-' and may only contain [A-Za-z0-9._:-]"
        ));
    }
    Ok(())
}

/// Safety check for a file path passed to ssh (`knownHosts`, `keyPath`):
/// no leading `-`, so the value can never be read as an ssh option.
pub fn validate_no_leading_dash(value: &str, what: &str) -> Result<(), String> {
    if value.starts_with('-') {
        return Err(format!("{what} {value:?} must not start with '-'"));
    }
    Ok(())
}

impl Config {
    /// Parse a YAML configuration file.
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        let config: Config = serde_yaml::from_str(&text)
            .map_err(|err| format!("{}: invalid configuration: {err}", path.display()))?;
        config.validate().map_err(|errors| {
            format!(
                "{}: invalid configuration:\n{}",
                path.display(),
                errors.join("\n")
            )
        })?;
        Ok(config)
    }

    /// The Kubernetes names of the admission nodes, in their order.
    pub fn admission_kubernetes_nodes(&self, admission: &AdmissionSettings) -> Vec<String> {
        admission
            .nodes
            .iter()
            .filter_map(|name| self.nodes.iter().find(|node| node.name == *name))
            .filter_map(|node| node.kubernetes_node.clone())
            .collect()
    }

    /// Full validation; returns every problem found, not just the first.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors: Vec<String> = Vec::new();

        if self.api_version != API_VERSION {
            errors.push(format!(
                "apiVersion must be {API_VERSION:?}, got {:?}",
                self.api_version
            ));
        }
        if self.nodes.is_empty() {
            errors.push("at least one node is required".to_string());
        }

        let mut listen_ports: Vec<(u16, String)> = Vec::new();
        if let Some(admin) = &self.admin {
            match parse_listen_addr(&admin.listen, "admin listen") {
                Ok(addr) => listen_ports.push((addr.port, "admin listen".to_string())),
                Err(err) => errors.push(err),
            }
        }
        if let Some(agent) = &self.agent {
            // The agent bind address is explicit: no implicit 0.0.0.0.
            match parse_target_addr(&agent.listen, "agent listen") {
                Ok(addr) => listen_ports.push((addr.port, "agent listen".to_string())),
                Err(err) => errors.push(err),
            }
            if !agent.urls.is_empty() && agent.token.is_none() && agent.token_file.is_none() {
                errors.push(
                    "agent: a bearer token is required when agent.urls is set (token or tokenFile)"
                        .to_string(),
                );
            }
            // The token file must exist and be readable wherever the
            // configuration is validated.
            if let Err(err) = resolve_agent_token(agent) {
                errors.push(err);
            }
            for url in &agent.urls {
                if let Err(err) = validate_agent_url(url) {
                    errors.push(format!("agent urls: {err}"));
                }
            }
            if let Some(broadcast) = &agent.default_broadcast {
                if parse_ipv4(broadcast).is_none() {
                    errors.push(format!(
                        "agent defaultBroadcast {broadcast:?} must be an IPv4 address"
                    ));
                }
            }
        }

        let mut seen_names: HashSet<String> = HashSet::new();
        let mut seen_macs: HashSet<String> = HashSet::new();
        let mut seen_sleep_hosts: HashSet<String> = HashSet::new();
        let mut seen_sleep_nodes: HashSet<&str> = HashSet::new();
        for node in &self.nodes {
            let label = format!("node {:?}", node.name);
            if node.name.is_empty() || node.name.chars().any(char::is_whitespace) {
                errors.push(format!(
                    "{label}: name must be a non-empty string without spaces"
                ));
            } else if !seen_names.insert(node.name.clone()) {
                errors.push(format!("duplicate node name: {:?}", node.name));
            }

            match normalize_mac(&node.mac) {
                Some(mac) => {
                    if !seen_macs.insert(mac) {
                        errors.push(format!("{label}: duplicate MAC address {:?}", node.mac));
                    }
                }
                None => errors.push(format!(
                    "{label}: mac {:?} must be six hex bytes as aa:bb:cc:dd:ee:ff or aa-bb-cc-dd-ee-ff",
                    node.mac
                )),
            }

            if let Some(broadcast) = &node.broadcast {
                if parse_ipv4(broadcast).is_none() {
                    errors.push(format!(
                        "{label}: broadcast {broadcast:?} must be an IPv4 address"
                    ));
                }
            }

            if node.wake.is_empty() {
                errors.push(format!("{label}: at least one wake method is required"));
            }
            for method in &node.wake {
                match method {
                    WakeMethod::WolUdp => {}
                    WakeMethod::WolAgent => {
                        if self
                            .agent
                            .as_ref()
                            .is_none_or(|agent| agent.urls.is_empty())
                        {
                            errors.push(format!(
                                "{label}: wake method wol-agent requires agent.urls to be configured"
                            ));
                        }
                    }
                    WakeMethod::SshRelay {
                        host,
                        user,
                        key_path,
                        known_hosts,
                        connect_timeout_seconds,
                        ..
                    } => {
                        if let Err(err) =
                            validate_ssh_ident(host, &format!("{label} ssh-relay host"))
                        {
                            errors.push(err);
                        }
                        if let Err(err) =
                            validate_ssh_ident(user, &format!("{label} ssh-relay user"))
                        {
                            errors.push(err);
                        }
                        if known_hosts.is_empty() {
                            errors.push(format!(
                                "{label}: ssh-relay requires knownHosts (host keys are verified strictly)"
                            ));
                        } else if let Err(err) = validate_no_leading_dash(
                            known_hosts,
                            &format!("{label} ssh-relay knownHosts"),
                        ) {
                            errors.push(err);
                        }
                        if let Some(key_path) = key_path {
                            if let Err(err) = validate_no_leading_dash(
                                key_path,
                                &format!("{label} ssh-relay keyPath"),
                            ) {
                                errors.push(err);
                            }
                        }
                        if *connect_timeout_seconds == 0 {
                            errors.push(format!(
                                "{label}: ssh-relay connectTimeoutSeconds must be positive"
                            ));
                        }
                    }
                }
            }

            if node.wake_timeout_seconds == 0 {
                errors.push(format!("{label}: wakeTimeoutSeconds must be positive"));
            }
            if node.ready_poll_seconds == 0 {
                errors.push(format!("{label}: readyPollSeconds must be positive"));
            }

            if let Some(ready) = &node.ready {
                if let Some(tcp) = &ready.tcp {
                    if let Err(err) = parse_target_addr(tcp, &format!("{label} ready.tcp")) {
                        errors.push(err);
                    }
                }
                if ready.kubernetes_node_ready == Some(true)
                    && node.kubernetes_node.as_deref().unwrap_or("").is_empty()
                {
                    errors.push(format!(
                        "{label}: ready.kubernetesNodeReady requires kubernetesNode"
                    ));
                }
            }

            if let Some(sleep) = &node.sleep {
                if self.interlock.is_none() || self.leader_election.is_none() {
                    errors.push(format!(
                        "{label}: sleep requires the interlock and leaderElection sections"
                    ));
                }
                if node.kubernetes_node.as_deref().unwrap_or("").is_empty() {
                    errors.push(format!("{label}: sleep requires kubernetesNode"));
                }
                if let Some(name) = &node.kubernetes_node {
                    if !seen_sleep_nodes.insert(name) {
                        errors.push(format!(
                            "{label}: another node with sleep has the kubernetesNode {name:?}"
                        ));
                    }
                }
                // The name becomes a part of a ConfigMap key.
                if !node
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                {
                    errors.push(format!(
                        "{label}: the name of a node with sleep may only contain [A-Za-z0-9._-]"
                    ));
                }
                if !(1..=1440).contains(&sleep.idle_after_minutes) {
                    errors.push(format!(
                        "{label}: sleep idleAfterMinutes must be between 1 and 1440"
                    ));
                }
                if let Err(err) = sleep.power_guard() {
                    errors.push(format!("{label}: sleep: {err}"));
                }
                if !seen_sleep_hosts.insert(sleep.host.to_ascii_lowercase()) {
                    errors.push(format!("{label}: duplicate sleep host {:?}", sleep.host));
                }
            }
        }

        let mut seen_trigger_ports: HashSet<u16> = HashSet::new();
        let mut seen_tcp_targets: HashSet<String> = HashSet::new();
        for (index, trigger) in self.triggers.iter().enumerate() {
            if let Some(http) = &trigger.http {
                let label = format!("trigger http #{index}");
                match parse_target_addr(&http.listen, &format!("{label} listen")) {
                    Ok(addr) => {
                        if !seen_trigger_ports.insert(addr.port) {
                            errors.push(format!("{label}: duplicate listen port {}", addr.port));
                        } else {
                            listen_ports.push((addr.port, label.clone()));
                        }
                    }
                    Err(err) => errors.push(err),
                }
                if !self.nodes.iter().any(|node| node.name == http.node) {
                    errors.push(format!(
                        "{label}: node {:?} is not one of the configured nodes",
                        http.node
                    ));
                }
                if http.hosts.is_empty() {
                    errors.push(format!("{label}: at least one host is required"));
                }
                let mut seen_hostnames: HashSet<String> = HashSet::new();
                for host in &http.hosts {
                    let host_label = format!("{label} host {:?}", host.hostname);
                    if host.hostname.is_empty() || host.hostname.contains([' ', '/']) {
                        errors.push(format!(
                            "{host_label}: hostname must be a non-empty bare hostname"
                        ));
                    } else if host.hostname.contains('*') && host.hostname != CATCH_ALL_HOST {
                        errors.push(format!(
                            "{host_label}: only the catch-all hostname \"*\" may contain '*'"
                        ));
                    } else if !seen_hostnames.insert(host.hostname.clone()) {
                        errors.push(format!("{label}: duplicate hostname {:?}", host.hostname));
                    }
                    if let Err(err) = parse_target_addr(&host.target, &host_label) {
                        errors.push(err);
                    }
                    for route in &host.path_routes {
                        if !route.prefix.starts_with('/') {
                            errors.push(format!(
                                "{host_label} path route {:?}: prefix must start with '/'",
                                route.prefix
                            ));
                        }
                        if let Err(err) = parse_target_addr(&route.target, &host_label) {
                            errors.push(err);
                        }
                    }
                }
                for path in &http.cached_paths {
                    if !path.starts_with('/') {
                        errors.push(format!("{label} cachedPaths {path:?}: must start with '/'"));
                    }
                }
            }
            if let Some(tcp) = &trigger.tcp {
                let label = format!("trigger tcp #{index}");
                match parse_target_addr(&tcp.listen, &format!("{label} listen")) {
                    Ok(addr) => {
                        if !seen_trigger_ports.insert(addr.port) {
                            errors.push(format!("{label}: duplicate listen port {}", addr.port));
                        } else {
                            listen_ports.push((addr.port, label.clone()));
                        }
                    }
                    Err(err) => errors.push(err),
                }
                match parse_target_addr(&tcp.target, &format!("{label} target")) {
                    Ok(addr) => {
                        // Ports behaviors of test_ssh_config.py: a target may
                        // only be used by one listener, so every session of
                        // one node wakes through one endpoint.
                        if !seen_tcp_targets.insert(addr.to_string()) {
                            errors.push(format!("{label}: duplicate tcp target {}", tcp.target));
                        }
                    }
                    Err(err) => errors.push(err),
                }
                if !self.nodes.iter().any(|node| node.name == tcp.node) {
                    errors.push(format!(
                        "{label}: node {:?} is not one of the configured nodes",
                        tcp.node
                    ));
                }
                if tcp.probe_timeout_seconds == 0 {
                    errors.push(format!("{label}: probeTimeoutSeconds must be positive"));
                }
                if tcp.wake_timeout_seconds == 0 {
                    errors.push(format!("{label}: wakeTimeoutSeconds must be positive"));
                }
                if tcp.idle_timeout_minutes == 0 {
                    errors.push(format!("{label}: idleTimeoutMinutes must be positive"));
                }
                if tcp.max_buffer_bytes == 0 {
                    errors.push(format!("{label}: maxBufferBytes must be positive"));
                }
                if tcp.max_buffer_bytes > MAX_BUFFER_BYTES_CAP {
                    errors.push(format!(
                        "{label}: maxBufferBytes must be at most {MAX_BUFFER_BYTES_CAP} (1 MiB)"
                    ));
                }
                if tcp.max_sessions == 0 {
                    errors.push(format!("{label}: maxSessions must be positive"));
                }
                if tcp.flush_timeout_seconds == 0 {
                    errors.push(format!("{label}: flushTimeoutSeconds must be positive"));
                }
                if tcp.gate_timeout_seconds == 0 {
                    errors.push(format!("{label}: gateTimeoutSeconds must be positive"));
                }
                if tcp.reconcile_interval_seconds == 0 {
                    errors.push(format!(
                        "{label}: reconcileIntervalSeconds must be positive"
                    ));
                }
            }
            if let Some(pods) = &trigger.pods {
                let label = format!("trigger pods #{index}");
                match self.nodes.iter().find(|node| node.name == pods.node) {
                    None => errors.push(format!(
                        "{label}: node {:?} is not one of the configured nodes",
                        pods.node
                    )),
                    // Only the sleep coordinator looks at pods.
                    Some(node) if node.sleep.is_none() => errors.push(format!(
                        "{label}: node {:?} needs a sleep section",
                        pods.node
                    )),
                    Some(_) => {}
                }
                if pods.namespace.is_empty() || pods.namespace.chars().any(char::is_whitespace) {
                    errors.push(format!(
                        "{label}: namespace {:?} must be a non-empty name without spaces",
                        pods.namespace
                    ));
                }
            }
            let kinds = [
                trigger.http.is_some(),
                trigger.tcp.is_some(),
                trigger.pods.is_some(),
            ];
            if kinds.iter().filter(|set| **set).count() != 1 {
                errors.push(format!(
                    "trigger #{index}: exactly one of http, tcp or pods is required"
                ));
            }
        }

        if let Some(shutdown) = &self.shutdown {
            if shutdown.drain_timeout_seconds == 0 {
                errors.push("shutdown: drainTimeoutSeconds must be positive".to_string());
            }
        }

        if let Some(leader) = &self.leader_election {
            if self.interlock.is_none() {
                errors.push("leaderElection: requires the interlock section".to_string());
            }
            if leader.lease_name.is_empty() || leader.lease_name.chars().any(char::is_whitespace) {
                errors.push(format!(
                    "leaderElection: leaseName {:?} must be a non-empty name without spaces",
                    leader.lease_name
                ));
            }
            if leader.lease_duration_seconds == 0 {
                errors.push("leaderElection: leaseDurationSeconds must be positive".to_string());
            }
            if leader.renew_interval_seconds == 0 {
                errors.push("leaderElection: renewIntervalSeconds must be positive".to_string());
            }
            if leader.retry_period_seconds == 0 {
                errors.push("leaderElection: retryPeriodSeconds must be positive".to_string());
            }
            // The renew must leave room for a retry before the deadline: the
            // lease cannot expire between two successful renews.
            if leader.renew_interval_seconds >= leader.lease_duration_seconds {
                errors.push(format!(
                    "leaderElection: renewIntervalSeconds ({}) must be smaller than leaseDurationSeconds ({})",
                    leader.renew_interval_seconds, leader.lease_duration_seconds
                ));
            }
            if leader.retry_period_seconds > leader.renew_interval_seconds {
                errors.push(format!(
                    "leaderElection: retryPeriodSeconds ({}) must not exceed renewIntervalSeconds ({})",
                    leader.retry_period_seconds, leader.renew_interval_seconds
                ));
            }
        }

        if let Some(interlock) = &self.interlock {
            if interlock.configmap_name.is_empty()
                || interlock.configmap_name.chars().any(char::is_whitespace)
            {
                errors.push(format!(
                    "interlock: configmapName {:?} must be a non-empty name without spaces",
                    interlock.configmap_name
                ));
            }
            if interlock.heartbeat_interval_seconds == 0 {
                errors.push("interlock: heartbeatIntervalSeconds must be positive".to_string());
            }
            if interlock.entry_ttl_seconds == 0 {
                errors.push("interlock: entryTtlSeconds must be positive".to_string());
            }
            // One failed beat takes up to two intervals (the wait plus the
            // bounded call): it must not expire the entry of a busy replica.
            if interlock.heartbeat_interval_seconds.saturating_mul(2) >= interlock.entry_ttl_seconds
            {
                errors.push(format!(
                    "interlock: twice heartbeatIntervalSeconds ({}) must be smaller than entryTtlSeconds ({})",
                    interlock.heartbeat_interval_seconds, interlock.entry_ttl_seconds
                ));
            }
        }

        if let Some(admission) = &self.admission {
            match parse_target_addr(&admission.listen, "admission listen") {
                Ok(addr) => listen_ports.push((addr.port, "admission listen".to_string())),
                Err(err) => errors.push(err),
            }
            if self.admin.is_none() {
                let addr = parse_listen_addr(DEFAULT_ADMIN_LISTEN, "admin listen");
                listen_ports.extend(addr.map(|addr| (addr.port, "admin listen".to_string())));
            }
            for (field, value) in [
                ("namespace", &admission.namespace),
                ("instance", &admission.instance),
                ("storageClass", &admission.storage_class),
                ("certPath", &admission.cert_path),
                ("keyPath", &admission.key_path),
            ] {
                if value.is_empty() || value.chars().any(char::is_whitespace) {
                    errors.push(format!(
                        "admission: {field} {value:?} must be a non-empty string without spaces"
                    ));
                }
            }
            if admission.nodes.is_empty() {
                errors.push("admission: at least one node is required".to_string());
            }
            let mut seen_kubernetes_nodes = HashSet::new();
            for name in self.admission_kubernetes_nodes(admission) {
                if !seen_kubernetes_nodes.insert(name.clone()) {
                    errors.push(format!("admission: duplicate kubernetesNode {name:?}"));
                }
            }
            let mut seen_nodes: HashSet<&str> = HashSet::new();
            for name in &admission.nodes {
                if !seen_nodes.insert(name) {
                    errors.push(format!("admission: duplicate node {name:?}"));
                    continue;
                }
                let Some(node) = self.nodes.iter().find(|node| node.name == *name) else {
                    errors.push(format!(
                        "admission: node {name:?} is not one of the configured nodes"
                    ));
                    continue;
                };
                if node.sleep.is_none() {
                    errors.push(format!("admission: node {name:?} needs a sleep section"));
                }
                if node.kubernetes_node.as_deref().unwrap_or("").is_empty() {
                    errors.push(format!("admission: node {name:?} needs kubernetesNode"));
                }
                // Gated pods must wake the node, and a finished pod still
                // holds its workspace there.
                let covered = |rule: &PodRule| {
                    rule.node == *name
                        && rule.namespace == admission.namespace
                        && rule.include_finished
                        && rule.label_selector.is_none()
                };
                if !self
                    .triggers
                    .iter()
                    .filter_map(|trigger| trigger.pods.as_ref())
                    .any(covered)
                {
                    errors.push(format!(
                        "admission: node {name:?} needs a pods trigger for namespace {:?} with \
                         includeFinished: true and without a labelSelector",
                        admission.namespace
                    ));
                }
            }
        }

        // Duplicate listen ports across every listener in the configuration.
        listen_ports.sort_by_key(|(port, _)| *port);
        for window in listen_ports.windows(2) {
            let (port_a, what_a) = (&window[0].0, &window[0].1);
            let (port_b, what_b) = (&window[1].0, &window[1].1);
            if port_a == port_b {
                errors.push(format!(
                    "duplicate listen port {port_a}: used by both {what_a} and {what_b}"
                ));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

fn validate_agent_url(url: &str) -> Result<(), String> {
    let parsed =
        url::Url::parse(url).map_err(|err| format!("{url:?} is not a valid URL: {err}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "{url:?}: scheme must be http or https, got {other:?}"
            ))
        }
    }
    if parsed.host_str().unwrap_or("").is_empty() {
        return Err(format!("{url:?}: host must not be empty"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // Ports behaviors of tests/test_ssh_config.py (config validation: required
    // fields, port and timeout ranges, duplicate names/hosts/MACs, defaults)
    // to the v1alpha1 node model.
    use super::*;

    fn minimal_yaml() -> String {
        format!(
            r#"
apiVersion: {API_VERSION}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
"#
        )
    }

    fn parse(text: &str) -> Result<Config, Vec<String>> {
        let config: Config = serde_yaml::from_str(text).map_err(|err| vec![err.to_string()])?;
        config.validate()?;
        Ok(config)
    }

    fn node_yaml(body: &str) -> String {
        format!("apiVersion: {API_VERSION}\nnodes:\n{body}")
    }

    #[test]
    fn minimal_config_parses_with_defaults() {
        let config = parse(&minimal_yaml()).expect("valid");
        let node = &config.nodes[0];
        assert_eq!(node.name, "desktop");
        assert_eq!(node.wake_timeout_seconds, DEFAULT_WAKE_TIMEOUT_SECONDS);
        assert_eq!(node.ready_poll_seconds, DEFAULT_READY_POLL_SECONDS);
        assert!(node.broadcast.is_none());
        assert!(config.admin.is_none());
        assert!(config.agent.is_none());
    }

    #[test]
    fn wrong_api_version_is_rejected() {
        let text = minimal_yaml().replace(API_VERSION, "wol-proxy.io/v1");
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("apiVersion")),
            "errors: {errors:?}"
        );
    }

    #[test]
    fn missing_api_version_is_rejected() {
        let text = minimal_yaml().replace(&format!("apiVersion: {API_VERSION}\n"), "");
        assert!(parse(&text).is_err());
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let text = format!("{}\nbogus: true", minimal_yaml().trim_end());
        assert!(parse(&text).is_err());
    }

    #[test]
    fn empty_config_is_rejected() {
        let errors = parse(&format!("apiVersion: {API_VERSION}\n")).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("at least one node")),
            "{errors:?}"
        );
    }

    #[test]
    fn required_node_fields_are_enforced() {
        // Missing mac fails during deserialization.
        let text = node_yaml(
            r#"  - name: desktop
    wake: []
"#,
        );
        let errors = parse(&text).unwrap_err();
        assert!(errors.iter().any(|e| e.contains("mac")), "{errors:?}");

        // An empty wake list fails validation.
        let text = node_yaml(
            r#"  - name: desktop
    mac: "02:00:00:00:00:01"
    wake: []
"#,
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("wake method")),
            "{errors:?}"
        );
    }

    #[test]
    fn mac_forms_are_normalized_and_invalid_ones_rejected() {
        assert_eq!(
            parse_mac("02-aa-BB-01-02-03"),
            Some([0x02, 0xaa, 0xbb, 0x01, 0x02, 0x03])
        );
        assert_eq!(parse_mac("02:aabb:01:02:03:04"), None); // too many bytes
        assert_eq!(parse_mac("02:00:00:00:00"), None); // too short
        assert_eq!(parse_mac("zz:00:00:00:00:01"), None); // not hex
        let text = node_yaml(
            r#"  - name: desktop
    mac: "not-a-mac"
    wake:
      - method: wol-udp
"#,
        );
        let errors = parse(&text).unwrap_err();
        assert!(errors.iter().any(|e| e.contains("mac")), "{errors:?}");
    }

    #[test]
    fn duplicate_node_names_are_rejected() {
        let text = node_yaml(
            r#"  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
  - name: desktop
    mac: "02:00:00:00:00:02"
    wake:
      - method: wol-udp
"#,
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("duplicate node name")),
            "{errors:?}"
        );
    }

    #[test]
    fn duplicate_macs_are_rejected_case_insensitively() {
        let text = node_yaml(
            r#"  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
  - name: other
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
"#,
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("duplicate MAC")),
            "{errors:?}"
        );

        // Different separators and case still count as the same MAC.
        let text = node_yaml(
            r#"  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
  - name: other
    mac: "02-00-00-00-00-01"
    wake:
      - method: wol-udp
"#,
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("duplicate MAC")),
            "{errors:?}"
        );
    }

    #[test]
    fn duplicate_listen_ports_are_rejected() {
        let text = format!(
            r#"
apiVersion: {API_VERSION}
admin:
  listen: "0.0.0.0:9109"
agent:
  listen: "0.0.0.0:9109"
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("duplicate listen port 9109")),
            "{errors:?}"
        );
    }

    #[test]
    fn invalid_listen_and_target_addresses_are_rejected() {
        assert!(parse_listen_addr("9109", "x").is_err()); // no host part
        assert!(parse_listen_addr("0.0.0.0:0", "x").is_err()); // port 0
        assert!(parse_listen_addr("0.0.0.0:70000", "x").is_err()); // port range
        assert!(parse_listen_addr("0.0.0.0:abc", "x").is_err()); // not a number
        assert!(parse_target_addr(":22", "x").is_err()); // empty host
        assert!(parse_target_addr("host:", "x").is_err()); // empty port
        assert_eq!(parse_listen_addr(":9109", "x").unwrap().host, "0.0.0.0");
        assert_eq!(parse_target_addr("host:22", "x").unwrap().port, 22);
        assert_eq!(parse_listen_addr("[::1]:9109", "x").unwrap().host, "::1");
    }

    #[test]
    fn timeouts_must_be_positive() {
        for field in ["wakeTimeoutSeconds", "readyPollSeconds"] {
            let text = node_yaml(&format!(
                r#"  - name: desktop
    mac: "02:00:00:00:00:01"
    {field}: 0
    wake:
      - method: wol-udp
"#
            ));
            let errors = parse(&text).unwrap_err();
            assert!(
                errors.iter().any(|e| e.contains(field)),
                "{field}: {errors:?}"
            );
        }
    }

    #[test]
    fn broadcast_must_be_ipv4() {
        let text = node_yaml(
            r#"  - name: desktop
    mac: "02:00:00:00:00:01"
    broadcast: "not-an-ip"
    wake:
      - method: wol-udp
"#,
        );
        let errors = parse(&text).unwrap_err();
        assert!(errors.iter().any(|e| e.contains("broadcast")), "{errors:?}");
    }

    #[test]
    fn wol_agent_requires_agent_urls() {
        let text = node_yaml(
            r#"  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-agent
"#,
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("wol-agent requires agent.urls")),
            "{errors:?}"
        );

        // With agent.urls but no token the config is still invalid.
        let text = format!(
            r#"
apiVersion: {API_VERSION}
agent:
  listen: "127.0.0.1:9110"
  urls:
    - http://agent.example:9110
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-agent
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("bearer token")),
            "{errors:?}"
        );
    }

    #[test]
    fn agent_urls_must_be_http_or_https() {
        let text = format!(
            r#"
apiVersion: {API_VERSION}
agent:
  listen: "127.0.0.1:9110"
  token: "t"
  urls:
    - ftp://agent.example:9110
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(errors.iter().any(|e| e.contains("scheme")), "{errors:?}");
    }

    #[test]
    fn ssh_relay_requires_host_user_and_known_hosts() {
        let text = node_yaml(
            r#"  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: ssh-relay
        host: ""
        user: ""
        knownHosts: ""
"#,
        );
        let errors = parse(&text).unwrap_err();
        assert!(errors.iter().any(|e| e.contains("host")), "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("user")), "{errors:?}");
        assert!(
            errors.iter().any(|e| e.contains("knownHosts")),
            "{errors:?}"
        );
    }

    #[test]
    fn kubernetes_node_ready_requires_kubernetes_node() {
        let text = node_yaml(
            r#"  - name: desktop
    mac: "02:00:00:00:00:01"
    ready:
      kubernetesNodeReady: true
    wake:
      - method: wol-udp
"#,
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("kubernetesNodeReady requires kubernetesNode")),
            "{errors:?}"
        );
    }

    #[test]
    fn unknown_wake_method_is_rejected() {
        let text = node_yaml(
            r#"  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: telepathy
"#,
        );
        assert!(parse(&text).is_err());
    }

    #[test]
    fn agent_listen_is_required_and_must_be_explicit() {
        // No listen: the agent section fails to parse.
        let text = format!(
            r#"
apiVersion: {API_VERSION}
agent:
  token: "t"
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("listen")),
            "listen must be required: {errors:?}"
        );

        // ":9110" would bind every interface implicitly: rejected.
        let text = format!(
            r#"
apiVersion: {API_VERSION}
agent:
  listen: ":9110"
  token: "t"
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("agent listen")),
            "an implicit bind must be rejected: {errors:?}"
        );
    }

    #[test]
    fn missing_token_file_fails_validation_with_the_path() {
        let text = format!(
            r#"
apiVersion: {API_VERSION}
agent:
  listen: "127.0.0.1:9110"
  tokenFile: /nonexistent/wol-proxy/agent-token
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(
                |e| e.contains("tokenFile") && e.contains("/nonexistent/wol-proxy/agent-token")
            ),
            "{errors:?}"
        );
    }

    #[test]
    fn empty_token_file_fails_validation() {
        let dir = std::env::temp_dir().join("wol-proxy-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("empty-token");
        std::fs::write(&path, "  \n").unwrap();
        let path = path.display().to_string();
        let text = format!(
            r#"
apiVersion: {API_VERSION}
agent:
  listen: "127.0.0.1:9110"
  tokenFile: {path}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(errors.iter().any(|e| e.contains("empty")), "{errors:?}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn full_example_config_is_valid() {
        let text = format!(
            r#"
apiVersion: {API_VERSION}
admin:
  listen: "0.0.0.0:9109"
agent:
  listen: "0.0.0.0:9110"
  token: "local-testing-only"
  defaultBroadcast: "192.0.2.255"
  urls:
    - http://192.0.2.10:9110
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    broadcast: "192.0.2.255"
    kubernetesNode: worker-1
    wake:
      - method: wol-udp
      - method: wol-agent
      - method: ssh-relay
        host: "192.0.2.10"
        user: relay
        keyPath: /etc/wol-proxy/relay-key
        knownHosts: /etc/wol-proxy/known_hosts
    ready:
      tcp: "192.0.2.20:22"
      kubernetesNodeReady: true
    wakeTimeoutSeconds: 180
  - name: media
    mac: "02:00:00:00:00:02"
    wake:
      - method: wol-udp
    ready:
      kubernetesNodeReady: true
    kubernetesNode: worker-2
triggers:
  - http:
      listen: "0.0.0.0:8080"
      node: desktop
      wakeMode: wakePage
      hosts:
        - hostname: app.example
          target: "192.0.2.30:8000"
          pathRoutes:
            - prefix: /api
              target: "192.0.2.30:9000"
      cachedPaths:
        - /api/health
      cachedPathDefaults:
        /api/health: '{{"status": "starting"}}'
      wakePage:
        readyTitle: Up
"#
        );
        let config = parse(&text).expect("valid");
        let http = config.triggers[0].http.as_ref().expect("http trigger");
        assert_eq!(http.wake_mode, WakeMode::WakePage);
        assert_eq!(http.wake_page.ready_title, "Up");
    }

    #[test]
    fn http_trigger_parses_with_defaults() {
        // Ports the NodeGroupBackend/PathRoute parsing of wol_proxy/config.py
        // (hostname -> target, path prefix overrides, cached paths/defaults).
        let text = format!(
            r#"
apiVersion: {API_VERSION}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
triggers:
  - http:
      listen: "0.0.0.0:8080"
      node: desktop
      hosts:
        - hostname: app.example
          target: "192.0.2.30:8000"
"#
        );
        let config = parse(&text).expect("valid");
        let trigger = config.triggers[0].http.clone().expect("http trigger");
        assert_eq!(trigger.listen, "0.0.0.0:8080");
        assert_eq!(trigger.wake_mode, WakeMode::Blocking);
        assert_eq!(trigger.hosts.len(), 1);
        assert_eq!(trigger.hosts[0].target, "192.0.2.30:8000");
        assert!(trigger.cached_paths.is_empty());
        assert!(trigger.cached_path_defaults.is_empty());
        // Path routes resolve: first prefix match wins, else the host target.
        assert_eq!(trigger.hosts[0].resolve_target("/other"), "192.0.2.30:8000");
        let mut with_routes = trigger.hosts[0].clone();
        with_routes
            .path_routes
            .push(crate::config::PathRouteConfig {
                prefix: "/api".to_string(),
                target: "192.0.2.30:9000".to_string(),
            });
        assert_eq!(with_routes.resolve_target("/api/v1"), "192.0.2.30:9000");
        // Prefix matching is plain string prefixing, like Python's
        // `path.startswith(route.prefix)` — `/apidocs` matches `/api`.
        assert_eq!(with_routes.resolve_target("/apidocs"), "192.0.2.30:9000");
        assert_eq!(with_routes.resolve_target("/other"), "192.0.2.30:8000");
    }

    #[test]
    fn trigger_node_and_targets_are_validated() {
        let base = || {
            format!(
                r#"
apiVersion: {API_VERSION}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
triggers:
  - http:
      listen: "0.0.0.0:8080"
      node: desktop
      hosts:
        - hostname: app.example
          target: "192.0.2.30:8000"
"#
            )
        };

        // Unknown node reference.
        let errors = parse(&base().replace("node: desktop", "node: missing")).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("not one of the configured nodes")),
            "{errors:?}"
        );

        // Trigger port colliding with the admin listener.
        let text = format!(
            "admin:\n  listen: \"0.0.0.0:8080\"\n{}",
            base().trim_start_matches('\n')
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("duplicate listen port 8080")),
            "{errors:?}"
        );

        // Implicit bind address is rejected (host is required).
        let errors = parse(&base().replace("0.0.0.0:8080", ":8080")).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("listen") && e.contains("host")),
            "{errors:?}"
        );
    }

    #[test]
    fn trigger_hosts_and_paths_are_validated() {
        let text = format!(
            r#"
apiVersion: {API_VERSION}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
triggers:
  - http:
      listen: "0.0.0.0:8080"
      node: desktop
      hosts:
        - hostname: app.example
          target: "192.0.2.30:8000"
        - hostname: app.example
          target: "192.0.2.31:8000"
        - hostname: other.example
          target: "not-a-target"
          pathRoutes:
            - prefix: api
              target: "192.0.2.31:9000"
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("duplicate hostname")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("not-a-target") || e.contains("missing port")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("prefix must start with '/'")),
            "{errors:?}"
        );

        // No hosts at all is rejected.
        let text = format!(
            r#"
apiVersion: {API_VERSION}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
triggers:
  - http:
      listen: "0.0.0.0:8080"
      node: desktop
      hosts: []
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("at least one host")),
            "{errors:?}"
        );
    }

    #[test]
    fn catch_all_host_is_allowed_once_and_only_alone() {
        let with_hosts = |hostnames: &[&str]| {
            let hosts: String = hostnames
                .iter()
                .map(|name| {
                    format!(
                        "        - hostname: \"{name}\"\n          target: \"192.0.2.30:8000\"\n"
                    )
                })
                .collect();
            parse(&format!(
                r#"
apiVersion: {API_VERSION}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
triggers:
  - http:
      listen: "0.0.0.0:8080"
      node: desktop
      hosts:
{hosts}"#
            ))
        };
        assert!(with_hosts(&["*", "app.example"]).is_ok());
        let errors = with_hosts(&["*", "*"]).unwrap_err();
        assert!(errors[0].contains("duplicate hostname"), "{errors:?}");
        let errors = with_hosts(&["*.example"]).unwrap_err();
        assert!(errors[0].contains("catch-all"), "{errors:?}");
    }

    #[test]
    fn unknown_wake_mode_is_rejected() {
        let text = format!(
            r#"
apiVersion: {API_VERSION}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
triggers:
  - http:
      listen: "0.0.0.0:8080"
      node: desktop
      wakeMode: teleport
      hosts:
        - hostname: app.example
          target: "192.0.2.30:8000"
"#
        );
        assert!(parse(&text).is_err());
    }

    fn tcp_trigger_yaml() -> String {
        format!(
            r#"
apiVersion: {API_VERSION}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
triggers:
  - tcp:
      listen: "0.0.0.0:2222"
      target: "192.0.2.20:22"
      node: desktop
"#
        )
    }

    #[test]
    fn tcp_trigger_parses_with_defaults() {
        // Ports the SshTargetListener config parsing of wol_proxy/ssh.py
        // (test_ssh_config.py): listen/target/node are required and the
        // timeouts and buffer default to the Python values.
        let config = parse(&tcp_trigger_yaml()).expect("valid");
        let trigger = config.triggers[0].tcp.clone().expect("tcp trigger");
        assert!(config.triggers[0].http.is_none());
        assert_eq!(trigger.listen, "0.0.0.0:2222");
        assert_eq!(trigger.target, "192.0.2.20:22");
        assert_eq!(trigger.node, "desktop");
        assert_eq!(trigger.probe_timeout_seconds, 2);
        assert_eq!(trigger.wake_timeout_seconds, 300);
        assert_eq!(trigger.idle_timeout_minutes, 30);
        assert_eq!(trigger.max_buffer_bytes, 65536);
        assert_eq!(trigger.max_sessions, 256);
        assert_eq!(trigger.flush_timeout_seconds, 10);
        assert_eq!(trigger.gate_timeout_seconds, 10);
        assert_eq!(trigger.reconcile_interval_seconds, 60);
        assert_eq!(trigger.reject_banner, None);
        assert!(config.shutdown.is_none());
    }

    #[test]
    fn tcp_trigger_overrides_parse() {
        let text = tcp_trigger_yaml().replace(
            "node: desktop\n",
            "node: desktop\n      probeTimeoutSeconds: 5\n      wakeTimeoutSeconds: 60\n      idleTimeoutMinutes: 10\n      maxBufferBytes: 1024\n      maxSessions: 8\n      flushTimeoutSeconds: 7\n      gateTimeoutSeconds: 3\n      reconcileIntervalSeconds: 15\n      rejectBanner: \"nope\"\n",
        );
        let config = parse(&text).expect("valid");
        let trigger = config.triggers[0].tcp.clone().expect("tcp trigger");
        assert_eq!(trigger.probe_timeout_seconds, 5);
        assert_eq!(trigger.wake_timeout_seconds, 60);
        assert_eq!(trigger.idle_timeout_minutes, 10);
        assert_eq!(trigger.max_buffer_bytes, 1024);
        assert_eq!(trigger.max_sessions, 8);
        assert_eq!(trigger.flush_timeout_seconds, 7);
        assert_eq!(trigger.gate_timeout_seconds, 3);
        assert_eq!(trigger.reconcile_interval_seconds, 15);
        assert_eq!(trigger.reject_banner.as_deref(), Some("nope"));
    }

    #[test]
    fn tcp_trigger_requires_the_node_to_exist() {
        // Ports the node reference check of test_ssh_config.py.
        let errors =
            parse(&tcp_trigger_yaml().replace("node: desktop", "node: missing")).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("not one of the configured nodes")),
            "{errors:?}"
        );
    }

    #[test]
    fn tcp_trigger_rejects_duplicate_listen_ports() {
        // Ports the duplicate-listener-port check of test_ssh_config.py:
        // every listener (http, tcp, admin, agent) binds a unique port.
        let text = format!(
            "admin:\n  listen: \"0.0.0.0:2222\"\n{}",
            tcp_trigger_yaml().trim_start_matches('\n')
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("duplicate listen port 2222")),
            "{errors:?}"
        );

        // Two TCP triggers on the same port.
        let text = format!(
            r#"
apiVersion: {API_VERSION}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
triggers:
  - tcp:
      listen: "0.0.0.0:2222"
      target: "192.0.2.20:22"
      node: desktop
  - tcp:
      listen: "0.0.0.0:2222"
      target: "192.0.2.21:22"
      node: desktop
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("duplicate listen port 2222")),
            "{errors:?}"
        );
    }

    #[test]
    fn tcp_trigger_rejects_duplicate_targets() {
        // Ports the one-listener-per-target rule of test_ssh_config.py.
        let text = format!(
            r#"
apiVersion: {API_VERSION}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    wake:
      - method: wol-udp
triggers:
  - tcp:
      listen: "0.0.0.0:2222"
      target: "192.0.2.20:22"
      node: desktop
  - tcp:
      listen: "0.0.0.0:2223"
      target: "192.0.2.20:22"
      node: desktop
"#
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("duplicate tcp target 192.0.2.20:22")),
            "{errors:?}"
        );
    }

    #[test]
    fn tcp_trigger_timeouts_must_be_positive() {
        for field in [
            "probeTimeoutSeconds",
            "wakeTimeoutSeconds",
            "idleTimeoutMinutes",
            "maxBufferBytes",
            "maxSessions",
            "flushTimeoutSeconds",
            "gateTimeoutSeconds",
            "reconcileIntervalSeconds",
        ] {
            let text = tcp_trigger_yaml().replace(
                "node: desktop\n",
                &format!("node: desktop\n      {field}: 0\n"),
            );
            let errors = parse(&text).unwrap_err();
            assert!(
                errors.iter().any(|e| e.contains(field)),
                "{field}: {errors:?}"
            );
        }
    }

    #[test]
    fn tcp_trigger_caps_the_buffer() {
        // One listener must not be able to buffer an unbounded amount per
        // connection: maxBufferBytes beyond 1 MiB is rejected.
        let text = tcp_trigger_yaml().replace(
            "node: desktop\n",
            "node: desktop\n      maxBufferBytes: 1048577\n",
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("maxBufferBytes must be at most 1048576")),
            "{errors:?}"
        );

        // The cap itself parses.
        let text = tcp_trigger_yaml().replace(
            "node: desktop\n",
            "node: desktop\n      maxBufferBytes: 1048576\n",
        );
        let config = parse(&text).expect("valid");
        assert_eq!(
            config.triggers[0].tcp.as_ref().unwrap().max_buffer_bytes,
            1048576
        );
    }

    #[test]
    fn trigger_requires_exactly_one_kind() {
        // Both kinds on one trigger entry.
        let text = tcp_trigger_yaml().replace(
            "      node: desktop\n",
            "      node: desktop\n    http:\n      listen: \"0.0.0.0:8080\"\n      node: desktop\n      hosts:\n        - hostname: app.example\n          target: \"192.0.2.30:8000\"\n",
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("exactly one of http, tcp or pods")),
            "{errors:?}"
        );

        // Neither kind set (an explicit null is no trigger).
        let text = tcp_trigger_yaml().replace(
            "  - tcp:\n      listen: \"0.0.0.0:2222\"\n      target: \"192.0.2.20:22\"\n      node: desktop\n",
            "  - tcp: null\n",
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("exactly one of http, tcp or pods")),
            "{errors:?}"
        );
    }

    #[test]
    fn shutdown_config_parses_and_defaults() {
        // Stage 3: the graceful drain timeout of TCP trigger sessions.
        let text = format!(
            "{}\nshutdown:\n  drainTimeoutSeconds: 15\n",
            tcp_trigger_yaml().trim_end()
        );
        let config = parse(&text).expect("valid");
        let shutdown = config.shutdown.expect("shutdown section");
        assert_eq!(shutdown.drain_timeout_seconds, 15);

        let config = parse(&tcp_trigger_yaml()).expect("valid");
        assert!(config.shutdown.is_none());
    }

    #[test]
    fn drain_timeout_must_be_positive() {
        let text = format!(
            "{}\nshutdown:\n  drainTimeoutSeconds: 0\n",
            tcp_trigger_yaml().trim_end()
        );
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("drainTimeoutSeconds")),
            "{errors:?}"
        );
    }

    #[test]
    fn leader_election_config_parses_with_defaults() {
        let text = format!(
            "{}\ninterlock: {{}}\nleaderElection:\n  leaseName: custom-lease\n",
            tcp_trigger_yaml().trim_end()
        );
        let config = parse(&text).expect("valid");
        let leader = config.leader_election.expect("leaderElection section");
        assert_eq!(leader.lease_name, "custom-lease");
        assert_eq!(leader.lease_duration_seconds, 15);
        assert_eq!(leader.renew_interval_seconds, 5);
        assert_eq!(leader.retry_period_seconds, 2);
        // Absent section: the behavior stays as before (no election).
        let config = parse(&tcp_trigger_yaml()).expect("valid");
        assert!(config.leader_election.is_none());
    }

    #[test]
    fn leader_election_timings_must_be_positive_and_ordered() {
        let base = tcp_trigger_yaml().trim_end().to_string();
        let cases = [
            ("leaseDurationSeconds: 0", "leaseDurationSeconds"),
            ("renewIntervalSeconds: 0", "renewIntervalSeconds"),
            ("retryPeriodSeconds: 0", "retryPeriodSeconds"),
            (
                "leaseDurationSeconds: 3\n  renewIntervalSeconds: 5",
                "must be smaller than leaseDurationSeconds",
            ),
            (
                "renewIntervalSeconds: 5\n  retryPeriodSeconds: 6",
                "must not exceed renewIntervalSeconds",
            ),
            ("leaseName: \"\"", "leaseName"),
        ];
        for (fields, expected) in cases {
            let text = format!("{base}\ninterlock: {{}}\nleaderElection:\n  {fields}\n");
            let errors = parse(&text).unwrap_err();
            assert!(
                errors.iter().any(|e| e.contains(expected)),
                "{fields}: {errors:?}"
            );
        }
        // A valid tightening parses.
        let text = format!(
            "{base}\ninterlock: {{}}\nleaderElection:\n  leaseDurationSeconds: 30\n  renewIntervalSeconds: 10\n  retryPeriodSeconds: 3\n"
        );
        assert!(parse(&text).is_ok());
    }

    #[test]
    fn interlock_config_parses_with_defaults() {
        let text = format!(
            "{}\ninterlock:\n  configmapName: custom-interlock\n",
            tcp_trigger_yaml().trim_end()
        );
        let config = parse(&text).expect("valid");
        let interlock = config.interlock.expect("interlock section");
        assert_eq!(interlock.configmap_name, "custom-interlock");
        assert_eq!(interlock.heartbeat_interval_seconds, 10);
        assert_eq!(interlock.entry_ttl_seconds, 45);
        // Absent section: the behavior stays as before (in-memory gate).
        let config = parse(&tcp_trigger_yaml()).expect("valid");
        assert!(config.interlock.is_none());
    }

    #[test]
    fn interlock_timings_must_be_positive_and_ordered() {
        let base = tcp_trigger_yaml().trim_end().to_string();
        let cases = [
            ("heartbeatIntervalSeconds: 0", "heartbeatIntervalSeconds"),
            ("entryTtlSeconds: 0", "entryTtlSeconds"),
            (
                "heartbeatIntervalSeconds: 60\n  entryTtlSeconds: 45",
                "must be smaller than entryTtlSeconds",
            ),
            ("configmapName: \"\"", "configmapName"),
        ];
        for (fields, expected) in cases {
            let text = format!("{base}\ninterlock:\n  {fields}\n");
            let errors = parse(&text).unwrap_err();
            assert!(
                errors.iter().any(|e| e.contains(expected)),
                "{fields}: {errors:?}"
            );
        }
        // A valid tightening parses.
        let text =
            format!("{base}\ninterlock:\n  heartbeatIntervalSeconds: 5\n  entryTtlSeconds: 20\n");
        assert!(parse(&text).is_ok());
    }

    fn sleep_yaml() -> String {
        format!(
            r#"
apiVersion: {API_VERSION}
interlock: {{}}
leaderElection: {{}}
nodes:
  - name: desktop
    mac: "02:00:00:00:00:01"
    kubernetesNode: k8s-desktop
    wake:
      - method: wol-udp
    sleep:
      idleAfterMinutes: 30
      host: "192.0.2.20"
      user: guard
      keyPath: /keys/guard
      knownHosts: /keys/known_hosts
  - name: media
    mac: "02:00:00:00:00:02"
    wake:
      - method: wol-udp
triggers:
  - pods:
      node: desktop
      namespace: builds
"#
        )
    }

    #[test]
    fn sleep_and_pods_config_parses() {
        let config = parse(&sleep_yaml()).expect("valid");
        let sleep = config.nodes[0].sleep.as_ref().unwrap();
        assert_eq!(sleep.idle_after_minutes, 30);
        assert!(config.nodes[1].sleep.is_none());
        assert_eq!(config.triggers[0].pods.as_ref().unwrap().node, "desktop");
    }

    #[test]
    fn invalid_sleep_and_pods_config_is_rejected() {
        let second_host = r#"    sleep:
      idleAfterMinutes: 1440
      host: "192.0.2.20"
      user: guard
      keyPath: /keys/guard
      knownHosts: /keys/known_hosts
    kubernetesNode: k8s-media
triggers:
"#;
        let second_node = second_host
            .replace("192.0.2.20", "192.0.2.21")
            .replace("k8s-media", "k8s-desktop");
        for (from, to, expected) in [
            (
                "triggers:\n",
                second_node.as_str(),
                "another node with sleep has the kubernetesNode",
            ),
            ("interlock: {}\n", "", "sleep requires the interlock"),
            ("leaderElection: {}\n", "", "sleep requires the interlock"),
            (
                "    kubernetesNode: k8s-desktop\n",
                "",
                "sleep requires kubernetesNode",
            ),
            ("name: desktop", "name: desk/top", "may only contain"),
            ("Minutes: 30", "Minutes: 0", "between 1 and 1440"),
            ("Minutes: 30", "Minutes: 1441", "between 1 and 1440"),
            ("host: \"192.0.2.20\"", "host: \"-oX\"", "guard host"),
            ("user: guard", "user: \"a b\"", "guard user"),
            ("keyPath: /keys/guard", "keyPath: \"\"", "guard keyPath"),
            (
                "knownHosts: /keys/known_hosts",
                "knownHosts: \"-x\"",
                "guard knownHosts",
            ),
            ("triggers:\n", second_host, "duplicate sleep host"),
            ("node: desktop", "node: other", "not one of the configured"),
            ("node: desktop", "node: media", "needs a sleep section"),
            ("namespace: builds", "namespace: \"\"", "namespace"),
            ("user: guard", "user: guard\n      bogus: 1", "bogus"),
        ] {
            let text = sleep_yaml();
            assert!(text.contains(from), "{from}");
            let errors = parse(&text.replace(from, to)).unwrap_err();
            assert!(
                errors.iter().any(|error| error.contains(expected)),
                "{expected}: {errors:?}"
            );
        }
    }

    fn admission_yaml() -> String {
        format!(
            r#"{}
  - pods:
      node: gpu
      namespace: sandboxes
      includeFinished: true
  - pods:
      node: desktop
      namespace: sandboxes
      includeFinished: true
admission:
  listen: "0.0.0.0:8443"
  namespace: sandboxes
  instance: factory
  storageClass: shared
  deleteActor: system:serviceaccount:factory:control-plane
  nodes: [gpu, desktop]
  certPath: /tls/tls.crt
  keyPath: /tls/tls.key
"#,
            sleep_yaml()
                .replace("name: media", "name: gpu\n    kubernetesNode: k8s-gpu")
                .replace(
                    "triggers:",
                    r#"    sleep:
      idleAfterMinutes: 30
      host: "192.0.2.21"
      user: guard
      keyPath: /keys/guard
      knownHosts: /keys/known_hosts
triggers:"#
                )
                .trim_end()
        )
    }

    #[test]
    fn admission_config_parses_and_maps_the_node_names() {
        let config = parse(&admission_yaml()).expect("valid");
        let admission = config.admission.as_ref().unwrap();
        assert_eq!(admission.storage_class, "shared");
        assert_eq!(admission.nodes, ["gpu", "desktop"]);
        assert_eq!(
            config.admission_kubernetes_nodes(admission),
            ["k8s-gpu", "k8s-desktop"]
        );
    }

    #[test]
    fn invalid_admission_config_is_rejected() {
        let nodes = "nodes: [gpu, desktop]";
        let gpu_rule = "node: gpu\n      namespace: sandboxes\n      includeFinished: true";
        let admin = "admin:\n  listen: \"0.0.0.0:8443\"\ninterlock: {}\n";
        let http = "triggers:\n  - tcp:\n      listen: \"0.0.0.0:8443\"\n      \
                    target: \"192.0.2.20:22\"\n      node: desktop\n";
        for (from, to, expected) in [
            (nodes, "nodes: []", "at least one node is required"),
            (nodes, "nodes: [gpu, gpu]", "duplicate node"),
            (nodes, "nodes: [gpu, other]", "not one of the configured"),
            (
                "kubernetesNode: k8s-gpu",
                "",
                "\"gpu\" needs kubernetesNode",
            ),
            ("k8s-gpu", "k8s-desktop", "duplicate kubernetesNode"),
            (
                gpu_rule,
                "node: gpu\n      namespace: sandboxes",
                "needs a pods trigger",
            ),
            (
                gpu_rule,
                "node: gpu\n      namespace: other\n      includeFinished: true",
                "needs a pods trigger",
            ),
            (
                gpu_rule,
                "node: gpu\n      namespace: sandboxes\n      includeFinished: true\n      \
                 labelSelector: a=b",
                "needs a pods trigger",
            ),
            ("0.0.0.0:8443", ":8443", "admission listen"),
            ("0.0.0.0:8443", "0.0.0.0:9109", "duplicate listen port 9109"),
            ("interlock: {}\n", admin, "duplicate listen port 8443"),
            ("triggers:\n", http, "duplicate listen port 8443"),
            ("certPath: /tls/tls.crt", "certPath: \"\"", "certPath"),
            (
                "keyPath: /tls/tls.key",
                "keyPath: \"\"",
                "admission: keyPath",
            ),
            ("instance: factory", "instance: \"\"", "instance"),
            ("storageClass: shared", "storageClass: \"\"", "storageClass"),
            (
                "instance: factory",
                "instance: factory\n  bogus: 1",
                "bogus",
            ),
        ] {
            let text = admission_yaml();
            assert!(text.contains(from), "{from}");
            let errors = parse(&text.replace(from, to)).unwrap_err();
            assert!(
                errors.iter().any(|error| error.contains(expected)),
                "{expected}: {errors:?}"
            );
        }
        // A node that never sleeps cannot be fenced.
        let mut config = parse(&admission_yaml()).unwrap();
        config.nodes[1].sleep = None;
        let errors = config.validate().unwrap_err();
        assert!(
            errors.contains(&"admission: node \"gpu\" needs a sleep section".to_string()),
            "{errors:?}"
        );
    }

    #[test]
    fn leader_election_requires_the_interlock() {
        let text = format!("{}\nleaderElection: {{}}\n", tcp_trigger_yaml().trim_end());
        let errors = parse(&text).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("requires the interlock")),
            "{errors:?}"
        );
    }

    #[test]
    fn unknown_fields_in_the_new_sections_are_rejected() {
        let text = format!(
            "{}\ninterlock: {{}}\nleaderElection:\n  bogus: true\n",
            tcp_trigger_yaml().trim_end()
        );
        assert!(parse(&text).is_err());
        let text = format!(
            "{}\ninterlock:\n  bogus: true\n",
            tcp_trigger_yaml().trim_end()
        );
        assert!(parse(&text).is_err());
    }
}
