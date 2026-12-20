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
mod metrics;
mod node;
mod readiness;
mod tcp;
mod wake;
mod wake_page;
mod wol;

use config::Config;
use node::Node;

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
    // The shutdown signal fires once (SIGTERM/SIGINT); the TCP listeners use
    // their own receiver of the same signal to stop accepting and drain.
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel(1);
    tokio::spawn(async move {
        admin::shutdown_signal().await;
        let _ = shutdown_tx.send(());
    });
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
            tcp_triggers.spawn(async move {
                let node = nodes.get(&tcp_config.node).cloned().ok_or_else(|| {
                    format!("trigger node {:?} is not configured", tcp_config.node)
                })?;
                tcp::serve(
                    tcp_config,
                    node,
                    activity,
                    Arc::new(gate::AlwaysAllowGate),
                    drain,
                )
                .await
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
    // On the shutdown signal the HTTP triggers and the admin server stop at
    // once while the TCP listeners drain their sessions, then the process
    // exits cleanly.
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
                admin_task.abort();
                http_triggers.abort_all();
                while http_triggers.join_next().await.is_some() {}
                // The TCP listeners saw the signal too; wait for their drain.
                while tcp_triggers.join_next().await.is_some() {}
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
