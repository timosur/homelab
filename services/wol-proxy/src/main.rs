//! `wol-proxy` — wake-on-LAN proxy with node-group wake support.
//!
//! One binary, four subcommands:
//! - `serve` — run the proxies, TCP listeners and webhooks (stages 2+).
//! - `agent` — hostNetwork WoL relay (stage 1).
//! - `validate <config>` — parse and validate a configuration file.
//! - `wake <node>` — wake one configured node from the CLI.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand};

mod activity;
mod admin;
mod agent;
mod config;
mod gate;
mod http;
mod interlock;
mod leader;
mod metrics;
mod node;
mod readiness;
mod tcp;
mod wake;
mod wake_page;
mod wol;

use config::Config;
use node::Node;

/// After the configured drain timeout, a TCP trigger that still runs is
/// force-stopped; the grace period covers its cleanup. The grace must cover
/// the listener's whole shutdown tail, which in the worst case is
/// `3 × gate_timeout` (call it T): the bounded wait for the release queue to
/// drain is one T (`ReleaseQueue::shutdown`), and the final reconcile that
/// follows is bounded by the overall gate-call budget of `2 × T` (the mutex
/// wait plus the call itself, see `gate_call` in `tcp.rs`). The grace is
/// therefore `3 × max(gate_timeout) + 1 s` — derived from the config instead
/// of a fixed value, so a trigger is never cut off mid-cleanup and queued
/// releases are never lost, whatever gate timeout is configured.
fn hard_stop_grace(config: &Config) -> std::time::Duration {
    let max_gate_timeout = config
        .triggers
        .iter()
        .filter_map(|trigger| trigger.tcp.as_ref())
        .map(|tcp| tcp.gate_timeout_seconds)
        .max()
        .unwrap_or(config::default_gate_timeout());
    std::time::Duration::from_secs(max_gate_timeout * 3 + 1)
}

#[derive(Parser)]
#[command(name = "wol-proxy", version, about = "Wake-on-LAN proxy")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the service (admin endpoints only in stage 1).
    Serve {
        /// Path to the configuration file.
        #[arg(long, default_value = "/config/config.yaml")]
        config: PathBuf,
    },
    /// Run the WoL agent relay.
    Agent {
        /// Path to the configuration file.
        #[arg(long, default_value = "/config/config.yaml")]
        config: PathBuf,
    },
    /// Validate a configuration file.
    Validate {
        /// Path to the configuration file.
        config: PathBuf,
    },
    /// Wake one configured node and wait until it is ready.
    Wake {
        /// Node name from the configuration.
        node: String,
        /// Path to the configuration file.
        #[arg(long, default_value = "/config/config.yaml")]
        config: PathBuf,
    },
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let result = match cli.command {
        Command::Validate { config } => validate(&config),
        Command::Serve { config } => serve(&config).await,
        Command::Agent { config } => agent_cmd(&config).await,
        Command::Wake { node, config } => wake_cmd(&config, &node).await,
    };
    if let Err(err) = result {
        tracing::error!("{err}");
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn validate(path: &Path) -> Result<(), String> {
    let config = Config::load(path)?;
    println!(
        "{}: configuration OK ({} node(s))",
        path.display(),
        config.nodes.len()
    );
    Ok(())
}

async fn serve(path: &Path) -> Result<(), String> {
    let config = Config::load(path)?;
    metrics::init();
    let listen = config
        .admin
        .as_ref()
        .map(|admin| admin.listen.clone())
        .unwrap_or_else(|| config::DEFAULT_ADMIN_LISTEN.to_string());
    let agent_settings = agent_client_settings(&config)?;
    let activity = Arc::new(crate::activity::InMemoryActivity::new());

    // The shutdown signal fires once (SIGTERM/SIGINT) and is broadcast to
    // the listeners and the stage-4 background tasks.
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel(1);
    tokio::spawn(async move {
        admin::shutdown_signal().await;
        let _ = shutdown_tx.send(());
    });

    // The session gate and the leader election (stage 4): without the
    // `interlock` / `leaderElection` sections the behavior stays exactly as
    // before — the in-memory `AlwaysAllowGate` and no election. With them,
    // the gate counts through the shared ConfigMap interlock and the
    // election gates the (later-stage) coordinator on the Lease.
    let (gate, _leader_state) = build_stage4(&config, shutdown_rx.resubscribe()).await?;

    // One task per configured trigger; every listener shares the same `Node`
    // state machines (single-flight per node). Bind failures surface as task
    // errors and fail the whole serve loop below. HTTP and TCP triggers are
    // tracked separately: on shutdown the TCP listeners drain their sessions
    // while the HTTP triggers stop immediately.
    let nodes: HashMap<String, Node> = config
        .nodes
        .iter()
        .map(|node| {
            (
                node.name.clone(),
                Node::new(node.clone(), agent_settings.clone()),
            )
        })
        .collect();
    let mut http_triggers: tokio::task::JoinSet<Result<(), String>> = tokio::task::JoinSet::new();
    let mut tcp_triggers: tokio::task::JoinSet<Result<(), String>> = tokio::task::JoinSet::new();
    // Owned per trigger so the spawned tasks are `'static` (the config out
    // lives this function but the borrow checker cannot see it).
    let drain = std::time::Duration::from_secs(
        config
            .shutdown
            .as_ref()
            .map_or(tcp::DEFAULT_DRAIN.as_secs(), |shutdown| {
                shutdown.drain_timeout_seconds
            }),
    );
    // The force-stop grace covers each listener's whole shutdown tail (the
    // bounded release-queue drain plus the final reconcile); derived from
    // the config so a large gate timeout is not cut off by a fixed grace.
    let hard_stop_grace = hard_stop_grace(&config);
    for trigger in &config.triggers {
        if let Some(http_config) = trigger.http.as_ref() {
            let activity = activity.clone();
            let http_config = http_config.clone();
            let nodes = nodes.clone();
            http_triggers.spawn(async move {
                let node = nodes.get(&http_config.node).cloned().ok_or_else(|| {
                    format!("trigger node {:?} is not configured", http_config.node)
                })?;
                http::serve(http_config, node, activity).await
            });
        } else if let Some(tcp_config) = trigger.tcp.as_ref() {
            let activity = activity.clone();
            let tcp_config = tcp_config.clone();
            let nodes = nodes.clone();
            let gate = Arc::clone(&gate);
            // One receiver per TCP listener: the broadcast keeps every
            // listener's view of the signal alive.
            let shutdown = shutdown_rx.resubscribe();
            tcp_triggers.spawn(async move {
                let node = nodes.get(&tcp_config.node).cloned().ok_or_else(|| {
                    format!("trigger node {:?} is not configured", tcp_config.node)
                })?;
                tcp::serve(tcp_config, node, activity, gate, drain, shutdown).await
            });
        }
    }

    tracing::info!(
        nodes = config.nodes.len(),
        triggers = config.triggers.len(),
        "wol-proxy serve starting"
    );
    let listen_for_task = listen.clone();
    let mut admin_task = tokio::spawn(async move { admin::serve(&listen_for_task).await });

    // Fail fast: if the admin server or any trigger listener dies, the
    // process exits with its error (a bind failure surfaces immediately).
    // On the shutdown signal the HTTP triggers stop at once while the TCP
    // listeners drain their sessions; the admin server stays up until the
    // drain ends, then the process exits cleanly.
    let outcome = loop {
        // An empty JoinSet would resolve `join_next` immediately; park so
        // the select does not spin.
        let http_next = async {
            if http_triggers.is_empty() {
                std::future::pending::<Option<Result<Result<(), String>, tokio::task::JoinError>>>()
                    .await
            } else {
                http_triggers.join_next().await
            }
        };
        let tcp_next = async {
            if tcp_triggers.is_empty() {
                std::future::pending::<Option<Result<Result<(), String>, tokio::task::JoinError>>>()
                    .await
            } else {
                tcp_triggers.join_next().await
            }
        };
        tokio::select! {
            admin_result = &mut admin_task => {
                // Break (not `?`) so the cleanup below always runs.
                match admin_result {
                    Ok(outcome) => break outcome,
                    Err(_) => break Err("admin task panicked".to_string()),
                }
            }
            http_result = http_next => match http_result {
                Some(Ok(Err(err))) => break Err(format!("http trigger failed: {err}")),
                Some(Err(_)) => break Err("http trigger task panicked".to_string()),
                // A listener ended cleanly or the set drained: keep going.
                _ => {}
            },
            tcp_result = tcp_next => match tcp_result {
                Some(Ok(Err(err))) => break Err(format!("tcp trigger failed: {err}")),
                Some(Err(_)) => break Err("tcp trigger task panicked".to_string()),
                _ => {}
            },
            _ = shutdown_rx.recv() => {
                // The listeners saw the signal too: the admin server stays up
                // while the TCP sessions drain, then everything stops. A stuck
                // session cannot outlive the drain by more than the grace,
                // which covers the listener's shutdown tail.
                http_triggers.abort_all();
                while http_triggers.join_next().await.is_some() {}
                let drain_done = tokio::time::timeout(drain + hard_stop_grace, async {
                    while tcp_triggers.join_next().await.is_some() {}
                })
                .await;
                if drain_done.is_err() {
                    tracing::warn!(
                        "a tcp trigger did not finish draining within the grace period; \
                         forcing its shutdown"
                    );
                    tcp_triggers.abort_all();
                }
                while tcp_triggers.join_next().await.is_some() {}
                // The drain ended: the admin server comes down now.
                admin_task.abort();
                let _ = (&mut admin_task).await;
                break Ok(());
            }
        }
    };
    admin_task.abort();
    http_triggers.abort_all();
    tcp_triggers.abort_all();
    while http_triggers.join_next().await.is_some() {}
    while tcp_triggers.join_next().await.is_some() {}
    outcome
}

async fn agent_cmd(path: &Path) -> Result<(), String> {
    let config = Config::load(path)?;
    let agent = config
        .agent
        .as_ref()
        .ok_or_else(|| "agent section is required for the agent subcommand".to_string())?;
    agent::serve(agent).await
}

async fn wake_cmd(path: &Path, node_name: &str) -> Result<(), String> {
    let config = Config::load(path)?;
    let agent = agent_client_settings(&config)?;
    metrics::init();
    let node = config
        .nodes
        .iter()
        .find(|node| node.name == node_name)
        .ok_or_else(|| {
            format!(
                "unknown node {node_name:?}; configured nodes: {}",
                config
                    .nodes
                    .iter()
                    .map(|node| node.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
    let node = Node::new(node.clone(), agent);
    match node.wake().await {
        Ok(()) => {
            println!("node {node_name:?} is ready");
            Ok(())
        }
        Err(err) => Err(format!("wake failed: {err}")),
    }
}

/// Build the stage-4 gate and leader election from the configuration.
///
/// Without the `interlock` section the session gate stays the stage-3
/// in-memory `AlwaysAllowGate` (and without `leaderElection` no election
/// task runs — every replica behaves as before). With them the kube client
/// is built from the environment (`KUBERNETES_SERVICE_HOST`/`PORT`, the
/// in-cluster service account) and the gate counts through the shared
/// ConfigMap interlock while the election task publishes the "is leader"
/// state on the returned watch receiver.
async fn build_stage4(
    config: &Config,
    shutdown: tokio::sync::broadcast::Receiver<()>,
) -> Result<
    (
        Arc<dyn crate::gate::SessionGate>,
        Option<tokio::sync::watch::Receiver<bool>>,
    ),
    String,
> {
    use crate::gate::{AlwaysAllowGate, SessionGate};

    // Without the interlock section the behavior stays exactly as before.
    let Some(interlock_config) = config.interlock.as_ref() else {
        if config.leader_election.is_some() {
            return Err(
                "leaderElection requires the interlock section (the Lease and \
                 the ConfigMap live in the same namespace and use the same kube client)"
                    .to_string(),
            );
        }
        return Ok((Arc::new(AlwaysAllowGate), None));
    };

    let namespace = std::env::var("POD_NAMESPACE").map_err(|_| {
        "POD_NAMESPACE must be set when the interlock section is configured".to_string()
    })?;
    let pod_name = std::env::var("POD_NAME")
        .map_err(|_| "POD_NAME must be set when the interlock section is configured".to_string())?;

    // The kube client: the in-cluster service account (the same rustls
    // crypto provider as the rest of the binary — the kube dependency is
    // built with `rustls-tls` only, sharing aws-lc-rs with reqwest).
    let client = kube::Client::try_default()
        .await
        .map_err(|err| format!("cannot build the Kubernetes client: {err}"))?;

    // The ConfigMap interlock: this replica's activity entry plus the
    // heartbeat task that keeps it fresh.
    let api = Arc::new(interlock::kube_api::KubeConfigMapApi::new(
        client.clone(),
        namespace.clone(),
        interlock_config.configmap_name.clone(),
    ));
    let interlock = Arc::new(interlock::Interlock::new(
        api,
        pod_name.clone(),
        interlock::InterlockSettings {
            configmap_name: interlock_config.configmap_name.clone(),
            heartbeat_interval: std::time::Duration::from_secs(
                interlock_config.heartbeat_interval_seconds,
            ),
            entry_ttl: std::time::Duration::from_secs(interlock_config.entry_ttl_seconds),
        },
    ));
    let heartbeat_shutdown = shutdown.resubscribe();
    interlock::spawn_heartbeat(Arc::clone(&interlock), heartbeat_shutdown);
    let gate: Arc<dyn SessionGate> =
        Arc::new(interlock::InterlockGate::new(Arc::clone(&interlock)));

    // The Lease leader election: the coordinator (a later stage) gates on
    // the returned receiver; the task ends with the shutdown signal.
    let leader_state = config.leader_election.as_ref().map(|leader| {
        let api = Arc::new(leader::kube_api::KubeLeaseApi::new(
            client,
            namespace,
            leader.lease_name.clone(),
        ));
        let election = leader::LeaderElection::new(
            api,
            pod_name,
            leader::LeaderElectionSettings {
                lease_name: leader.lease_name.clone(),
                lease_duration: std::time::Duration::from_secs(leader.lease_duration_seconds),
                renew_interval: std::time::Duration::from_secs(leader.renew_interval_seconds),
                retry_period: std::time::Duration::from_secs(leader.retry_period_seconds),
            },
        );
        leader::spawn(election, shutdown)
    });

    tracing::info!(
        configmap = %interlock_config.configmap_name,
        pod = %pod_name,
        leader_election = config.leader_election.is_some(),
        "the stage-4 interlock gate is active"
    );
    Ok((gate, leader_state))
}

/// Build the `wol-agent` client settings from the configuration. Token-file
/// problems are reported with the path and the I/O error.
fn agent_client_settings(config: &Config) -> Result<Arc<wake::AgentClientSettings>, String> {
    let (urls, token, default_broadcast) = match config.agent.as_ref() {
        None => (Vec::new(), None, None),
        Some(agent) => {
            let token = crate::config::resolve_agent_token(agent)?;
            (agent.urls.clone(), token, agent.default_broadcast.clone())
        }
    };
    Ok(Arc::new(wake::AgentClientSettings::new(
        urls,
        token,
        default_broadcast,
    )))
}
