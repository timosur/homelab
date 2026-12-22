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
mod admission;
mod agent;
mod cluster;
mod config;
mod coordinator;
mod gate;
mod http;
mod interlock;
mod leader;
mod metrics;
mod node;
mod power_guard;
mod readiness;
mod tcp;
mod wake;
mod wake_page;
mod wol;
mod workspace;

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

    // Without the `interlock` section the gate stays the in-memory
    // `AlwaysAllowGate`.
    let stage4 = build_stage4(&config, activity.clone(), shutdown_rx.resubscribe()).await?;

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
    // The validation rejects `admission` without `interlock`.
    let sandbox = match (&config.admission, &stage4) {
        (Some(admission), Some(stage4)) => Some(Arc::new(workspace::SandboxGate::new(
            Arc::new(workspace::kube_api::KubeSandboxApi::new(
                stage4.client.clone(),
            )),
            stage4.configmap.clone(),
            admission.clone(),
            config.admission_kubernetes_nodes(admission),
        )?)),
        _ => None,
    };
    if let Some(Stage4 {
        client,
        interlock,
        leader: Some(leader),
        ..
    }) = &stage4
    {
        let sleep_nodes = sleep_nodes(&config, &nodes)?;
        if !sleep_nodes.is_empty() {
            let rules = config
                .triggers
                .iter()
                .filter_map(|trigger| trigger.pods.clone())
                .collect();
            let coordinator = coordinator::Coordinator {
                interlock: Arc::clone(interlock),
                activity: activity.clone(),
                observer: Arc::new(cluster::KubeCluster::new(client.clone())),
                demand: Arc::new(cluster::PodDemand::new(client.clone(), rules)),
                nodes: sleep_nodes,
                admission: sandbox.clone().map(|gate| coordinator::AdmissionGroup {
                    nodes: gate.settings().nodes.clone(),
                    gate,
                }),
            };
            // It ends with the election, which the shutdown signal stops.
            tokio::spawn(coordinator.run(leader.clone()));
        }
    }
    for node in nodes.values() {
        let node = node.clone();
        tokio::spawn(async move { node.detect_ready().await });
    }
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
            // One gate per listener: a reconcile covers only its sessions.
            let gate: Arc<dyn gate::SessionGate> = match &stage4 {
                Some(stage4) => {
                    Arc::new(interlock::InterlockGate::new(Arc::clone(&stage4.interlock)))
                }
                None => Arc::new(gate::AlwaysAllowGate),
            };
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
    // Every replica serves the webhook, also during the drain: it ends when
    // this set is dropped.
    let mut admission_task = tokio::task::JoinSet::new();
    if let Some(gate) = sandbox {
        admission_task.spawn(admission::serve(gate));
    }

    // Fail fast: if the admin server, the webhook or any trigger listener dies, the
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
            Some(result) = admission_task.join_next() => {
                break result.unwrap_or_else(|_| Err("admission task panicked".to_string()));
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

/// The nodes the coordinator may suspend.
fn sleep_nodes(
    config: &Config,
    nodes: &HashMap<String, Node>,
) -> Result<Vec<coordinator::SleepNode>, String> {
    config
        .nodes
        .iter()
        .filter_map(|node| Some((node, node.sleep.as_ref()?)))
        .map(|(node, sleep)| {
            Ok(coordinator::SleepNode {
                node: nodes[&node.name].clone(),
                kubernetes_node: node.kubernetes_node.clone().unwrap_or_default(),
                idle_after: std::time::Duration::from_secs(sleep.idle_after_minutes * 60),
                guard: Arc::new(sleep.power_guard()?),
            })
        })
        .collect()
}

/// The Kubernetes-backed parts.
struct Stage4 {
    client: kube::Client,
    configmap: Arc<interlock::kube_api::KubeConfigMapApi>,
    interlock: Arc<interlock::Interlock>,
    /// Whether this process is the leader.
    leader: Option<tokio::sync::watch::Receiver<bool>>,
}

/// A client without the built-in retries on 429, 503 and 504. They also repeat
/// writes, and the answer to a repeated write hides that the first one landed
/// or may still land.
fn kube_client(mut config: kube::Config) -> Result<kube::Client, String> {
    config.default_retry = false;
    kube::Client::try_from(config)
        .map_err(|err| format!("cannot build the Kubernetes client: {err}"))
}

/// Start the ConfigMap interlock and the leader election, when configured.
/// The kube client uses the in-cluster service account.
async fn build_stage4(
    config: &Config,
    activity: Arc<activity::InMemoryActivity>,
    shutdown: tokio::sync::broadcast::Receiver<()>,
) -> Result<Option<Stage4>, String> {
    // The validation rejects `leaderElection` without `interlock`.
    let Some(interlock_config) = config.interlock.as_ref() else {
        return Ok(None);
    };

    let namespace = std::env::var("POD_NAMESPACE").map_err(|_| {
        "POD_NAMESPACE must be set when the interlock section is configured".to_string()
    })?;
    let pod_name = std::env::var("POD_NAME")
        .map_err(|_| "POD_NAME must be set when the interlock section is configured".to_string())?;

    let client = kube_client(
        kube::Config::infer()
            .await
            .map_err(|err| format!("cannot build the Kubernetes client: {err}"))?,
    )?;

    // The ConfigMap interlock: this replica's activity entry plus the
    // heartbeat task that keeps it fresh.
    let configmap = Arc::new(interlock::kube_api::KubeConfigMapApi::new(
        client.clone(),
        namespace.clone(),
        interlock_config.configmap_name.clone(),
    ));
    let interlock = Arc::new(interlock::Interlock::new(
        configmap.clone(),
        pod_name.clone(),
        interlock::InterlockSettings {
            heartbeat_interval: std::time::Duration::from_secs(
                interlock_config.heartbeat_interval_seconds,
            ),
            entry_ttl: std::time::Duration::from_secs(interlock_config.entry_ttl_seconds),
        },
        activity,
    ));
    interlock::spawn_heartbeat(Arc::clone(&interlock));

    // The Lease leader election: the coordinator gates on the receiver; the
    // task ends with the shutdown signal.
    let leader = config.leader_election.as_ref().map(|leader| {
        let api = Arc::new(leader::kube_api::KubeLeaseApi::new(
            client.clone(),
            namespace,
            leader.lease_name.clone(),
        ));
        let election = leader::LeaderElection::new(
            api,
            pod_name.clone(),
            leader::LeaderElectionSettings {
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
    Ok(Some(Stage4 {
        client,
        configmap,
        interlock,
        leader,
    }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use interlock::{ConfigMapApi, ConfigMapApiError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn the_kube_client_sends_a_write_once_and_keeps_the_status() {
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&requests);
        let app = axum::Router::new().fallback(move || async move {
            seen.fetch_add(1, Ordering::SeqCst);
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = kube_client(kube::Config::new(url.parse().unwrap())).unwrap();
        let api =
            interlock::kube_api::KubeConfigMapApi::new(client, "ns".into(), "interlock".into());
        let result = api.replace(Default::default()).await;
        assert!(
            matches!(result, Err(ConfigMapApiError::Status(503, _))),
            "{result:?}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }
}
