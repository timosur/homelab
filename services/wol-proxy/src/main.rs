//! `wol-proxy` — wake-on-LAN proxy with node-group wake support.
//!
//! One binary, four subcommands:
//! - `serve` — run the proxies, TCP listeners and webhooks (stages 2+).
//! - `agent` — hostNetwork WoL relay (stage 1).
//! - `validate <config>` — parse and validate a configuration file.
//! - `wake <node>` — wake one configured node from the CLI.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand};

mod admin;
mod agent;
mod config;
mod metrics;
mod node;
mod readiness;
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
    tracing::info!(
        nodes = config.nodes.len(),
        "wol-proxy serve starting (admin endpoints only in stage 1)"
    );
    admin::serve(&listen).await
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
    Ok(Arc::new(wake::AgentClientSettings {
        urls,
        token,
        default_broadcast,
    }))
}
