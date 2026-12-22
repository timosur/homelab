//! Wake methods, tried in configured order.
//!
//! `wol-udp` sends the magic packet as UDP from this process. `wol-agent`
//! calls a `wol-proxy agent` (same binary, `agent` subcommand) over HTTP(S)
//! with a bearer token. `ssh-relay` runs `ssh <host> wakeonlan -i <broadcast>
//! <mac>` with strict host-key checking and a known_hosts file from config.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{NodeConfig, WakeMethod};
use crate::{metrics, wol};

/// Try every configured wake method in order until one succeeds.
pub async fn wake_node(config: Arc<NodeConfig>, agent: &AgentClientSettings) -> Result<(), String> {
    let methods = config.wake.clone();
    let mut errors = Vec::new();
    for method in &methods {
        metrics::record_attempt(&config.name, method.name());
        match wake_with(config.clone(), method, agent).await {
            Ok(()) => {
                metrics::record_success(&config.name);
                return Ok(());
            }
            Err(err) => {
                metrics::record_failure(&config.name, method.name());
                tracing::warn!(
                    node = %config.name,
                    method = method.name(),
                    "wake method failed: {err}"
                );
                errors.push(format!("{}: {err}", method.name()));
            }
        }
    }
    Err(format!(
        "all {} wake method(s) failed: {}",
        methods.len(),
        errors.join("; ")
    ))
}

async fn wake_with(
    config: Arc<NodeConfig>,
    method: &WakeMethod,
    agent: &AgentClientSettings,
) -> Result<(), String> {
    match method {
        WakeMethod::WolUdp => wake_udp(&config, agent).await,
        WakeMethod::WolAgent => wake_agent(&config, agent).await,
        WakeMethod::SshRelay {
            host,
            user,
            key_path,
            known_hosts,
            connect_timeout_seconds,
        } => {
            wake_ssh_relay(
                &config,
                agent,
                host,
                user,
                key_path.as_deref(),
                known_hosts,
                *connect_timeout_seconds,
            )
            .await
        }
    }
}

/// Send the magic packet from this process as a UDP broadcast.
async fn wake_udp(config: &NodeConfig, agent: &AgentClientSettings) -> Result<(), String> {
    let mac = crate::config::parse_mac(&config.mac)
        .ok_or_else(|| format!("invalid MAC {:?}", config.mac))?;
    let broadcast = wol::broadcast_for(
        config.broadcast.as_deref(),
        agent.default_broadcast.as_deref(),
    );
    wol::send_magic_packet(&mac, broadcast, 9)
        .await
        .map_err(|err| format!("wol-udp send to {broadcast}:9 failed: {err}"))
}

/// The agent endpoints and bearer token the `wol-agent` wake method needs.
/// Built once at startup from the configuration and passed into the wake
/// path (no process-global state, so tests never share settings).
#[derive(Debug, Clone, Default)]
pub struct AgentClientSettings {
    /// Agent base URLs, tried in order.
    pub urls: Vec<String>,
    /// Bearer token for `POST /v1/wake`.
    pub token: Option<String>,
    /// `agent.defaultBroadcast`: broadcast fallback for nodes without their
    /// own, used by the udp and ssh methods.
    pub default_broadcast: Option<String>,
    /// The HTTP client for `wake_agent`, built once instead of per call.
    client: Option<reqwest::Client>,
}

impl AgentClientSettings {
    /// Build the settings with their one HTTP client.
    pub fn new(
        urls: Vec<String>,
        token: Option<String>,
        default_broadcast: Option<String>,
    ) -> AgentClientSettings {
        // Targets are in-cluster/LAN agent endpoints, never through any
        // egress proxy the environment might advertise.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .no_proxy()
            .build()
            .expect("reqwest client builds with default configuration");
        AgentClientSettings {
            urls,
            token,
            default_broadcast,
            client: Some(client),
        }
    }
}

impl AgentClientSettings {
    /// The token, or a clear error when none is configured.
    fn token(&self) -> Result<&str, String> {
        self.token
            .as_deref()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| "no agent bearer token configured".to_string())
    }
}

/// Call the first reachable `wol-agent` with the bearer token.
async fn wake_agent(config: &NodeConfig, agent: &AgentClientSettings) -> Result<(), String> {
    if agent.urls.is_empty() {
        return Err("no agent.urls configured".to_string());
    }
    let token = agent.token()?;
    let mac = crate::config::parse_mac(&config.mac)
        .ok_or_else(|| format!("invalid MAC {:?}", config.mac))?;
    let body = serde_json::json!({
        "mac": crate::config::format_mac(&mac),
        "broadcast": config.broadcast,
    });
    let client = agent
        .client
        .as_ref()
        .ok_or_else(|| "agent HTTP client not initialized".to_string())?;
    let mut errors = Vec::new();
    for url in &agent.urls {
        let wake_url = format!("{}/v1/wake", url.trim_end_matches('/'));
        let result = client
            .post(&wake_url)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await;
        match result {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) => errors.push(format!("{wake_url} returned {}", response.status())),
            Err(err) => errors.push(format!("{wake_url}: {err}")),
        }
    }
    Err(errors.join("; "))
}

/// SSH relay: run `wakeonlan` on the relay host with strict host keys.
///
/// The arguments are passed to ssh without a shell, so configured values are
/// never interpreted as shell code. `ssh_args` re-validates every value
/// (see [`crate::config::validate_ssh_ident`]) and puts `--` before the
/// destination so nothing can be read as an ssh option.
async fn wake_ssh_relay(
    config: &NodeConfig,
    agent: &AgentClientSettings,
    host: &str,
    user: &str,
    key_path: Option<&str>,
    known_hosts: &str,
    connect_timeout_seconds: u64,
) -> Result<(), String> {
    let mac = crate::config::parse_mac(&config.mac)
        .ok_or_else(|| format!("invalid MAC {:?}", config.mac))?;
    let mac_arg = crate::config::format_mac(&mac);
    let broadcast = wol::broadcast_for(
        config.broadcast.as_deref(),
        agent.default_broadcast.as_deref(),
    )
    .to_string();

    let args = ssh_args(
        host,
        user,
        key_path,
        known_hosts,
        connect_timeout_seconds,
        &broadcast,
        &mac_arg,
    )?;
    let mut command = tokio::process::Command::new("ssh");
    command.args(&args);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    let timeout = Duration::from_secs(connect_timeout_seconds) + Duration::from_secs(15);
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| "ssh wake command timed out".to_string())?
        .map_err(|err| format!("ssh wake command failed to start: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "ssh wakeonlan exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Build the ssh argument list for the relay wake. Everything the config
/// supplies is validated first: `host` and `user` against
/// `[A-Za-z0-9._:-]` with no leading `-`, the file paths against a leading
/// `-`. The destination is preceded by `--`, and no shell is involved, so a
/// hostile configuration cannot inject options or commands.
fn ssh_args(
    host: &str,
    user: &str,
    key_path: Option<&str>,
    known_hosts: &str,
    connect_timeout_seconds: u64,
    broadcast: &str,
    mac: &str,
) -> Result<Vec<String>, String> {
    crate::config::validate_ssh_ident(host, "ssh-relay host")?;
    crate::config::validate_ssh_ident(user, "ssh-relay user")?;
    crate::config::validate_no_leading_dash(known_hosts, "ssh-relay knownHosts")?;
    if let Some(key_path) = key_path {
        crate::config::validate_no_leading_dash(key_path, "ssh-relay keyPath")?;
    }

    let mut args: Vec<String> = vec![
        "-o".to_string(),
        "StrictHostKeyChecking=yes".to_string(),
        "-o".to_string(),
        format!("UserKnownHostsFile={known_hosts}"),
        "-o".to_string(),
        format!("ConnectTimeout={connect_timeout_seconds}"),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "LogLevel=ERROR".to_string(),
    ];
    if let Some(key_path) = key_path {
        args.push("-i".to_string());
        args.push(key_path.to_string());
    }
    // Terminate ssh's own options; everything after is the destination and
    // the remote command.
    args.push("--".to_string());
    args.push(format!("{user}@{host}"));
    args.push("wakeonlan".to_string());
    args.push("-i".to_string());
    args.push(broadcast.to_string());
    args.push(mac.to_string());
    Ok(args)
}

#[cfg(test)]
mod tests {
    // Port behaviors of wol_proxy/wol.py (send_wol_packet via SSH) and the
    // approved wake-method decisions: magic packet from the pod, agent relay,
    // ssh-relay with strict host keys. The Python suite had no direct unit
    // tests for wol.py; these assert the contract directly.

    use super::*;

    #[test]
    fn ssh_args_use_strict_host_keys_and_terminate_options() {
        let args = ssh_args(
            "relay.example",
            "relay",
            Some("/run/keys/relay"),
            "/etc/known_hosts",
            5,
            "192.0.2.255",
            "02:00:00:00:00:01",
        )
        .unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("StrictHostKeyChecking=yes"), "{args:?}");
        assert!(
            joined.contains("UserKnownHostsFile=/etc/known_hosts"),
            "{args:?}"
        );
        assert!(joined.contains("BatchMode=yes"), "{args:?}");
        // The destination comes after `--`; nothing can be read as an option.
        let separator = args
            .iter()
            .position(|arg| arg == "--")
            .expect("`--` present");
        assert_eq!(args[separator + 1], "relay@relay.example");
        assert_eq!(
            &args[separator + 2..],
            ["wakeonlan", "-i", "192.0.2.255", "02:00:00:00:00:01"]
        );
        // No shell is involved: the remote command stays one argv entry.
        assert!(
            !args
                .iter()
                .any(|arg| arg == "sh" || arg == "-c" || arg == "bash"),
            "{args:?}"
        );
    }

    #[test]
    fn ssh_args_reject_option_injection_via_config_values() {
        // A leading `-` in host/user would be read as an ssh option.
        assert!(ssh_args(
            "-oProxyCommand=x",
            "relay",
            None,
            "/etc/known_hosts",
            5,
            "192.0.2.255",
            "02:00:00:00:00:01"
        )
        .is_err());
        assert!(ssh_args(
            "relay.example",
            "--foo=bar",
            None,
            "/etc/known_hosts",
            5,
            "192.0.2.255",
            "02:00:00:00:00:01"
        )
        .is_err());
        // Spaces and shell metacharacters never survive validation.
        assert!(ssh_args(
            "relay.example; rm -rf /",
            "relay",
            None,
            "/etc/known_hosts",
            5,
            "192.0.2.255",
            "02:00:00:00:00:01"
        )
        .is_err());
        assert!(ssh_args(
            "relay.example",
            "re lay",
            None,
            "/etc/known_hosts",
            5,
            "192.0.2.255",
            "02:00:00:00:00:01"
        )
        .is_err());
        // File paths must not start with `-` either.
        assert!(ssh_args(
            "relay.example",
            "relay",
            None,
            "-oFoo=bar",
            5,
            "192.0.2.255",
            "02:00:00:00:00:01"
        )
        .is_err());
        assert!(ssh_args(
            "relay.example",
            "relay",
            Some("-i"),
            "/etc/known_hosts",
            5,
            "192.0.2.255",
            "02:00:00:00:00:01"
        )
        .is_err());
    }

    #[tokio::test]
    async fn wake_ssh_relay_fails_cleanly_when_ssh_cannot_connect() {
        let config = Arc::new(crate::config::NodeConfig {
            name: "desktop".to_string(),
            mac: "02:00:00:00:00:01".to_string(),
            broadcast: Some("192.0.2.255".to_string()),
            kubernetes_node: None,
            wake: vec![],
            ready: None,
            wake_timeout_seconds: 5,
            ready_poll_seconds: 1,
            sleep: None,
        });
        // A MAC with shell metacharacters would be rejected at config parse
        // time; parse_mac re-validates here.
        let result = wake_ssh_relay(
            &config,
            &AgentClientSettings::default(),
            "192.0.2.10",
            "relay",
            None,
            "/nonexistent-known-hosts",
            1,
        )
        .await;
        // Either ssh is missing (error mentions spawn) or the connection fails;
        // both are errors, which is what matters: no success with strict keys.
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn invalid_mac_is_rejected_before_sending_anything() {
        let config = Arc::new(crate::config::NodeConfig {
            name: "desktop".to_string(),
            mac: "not-a-mac".to_string(),
            broadcast: None,
            kubernetes_node: None,
            wake: vec![],
            ready: None,
            wake_timeout_seconds: 5,
            ready_poll_seconds: 1,
            sleep: None,
        });
        assert!(wake_udp(&config, &AgentClientSettings::default())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn agent_without_configuration_fails_cleanly() {
        let config = Arc::new(crate::config::NodeConfig {
            name: "desktop".to_string(),
            mac: "02:00:00:00:00:01".to_string(),
            broadcast: None,
            kubernetes_node: None,
            wake: vec![WakeMethod::WolAgent],
            ready: None,
            wake_timeout_seconds: 5,
            ready_poll_seconds: 1,
            sleep: None,
        });
        // No urls: fails before any request.
        assert!(wake_agent(&config, &AgentClientSettings::default())
            .await
            .is_err());
        // A url but no token: fails with a clear error, no request.
        let settings = AgentClientSettings::new(vec!["http://127.0.0.1:1".to_string()], None, None);
        let err = wake_agent(&config, &settings).await.unwrap_err();
        assert!(err.contains("bearer token"), "{err}");
    }

    #[tokio::test]
    async fn wake_tries_methods_in_order_until_one_succeeds() {
        // wol-udp to 127.0.0.1 works locally; put a failing agent first.
        let settings = AgentClientSettings::new(
            vec!["http://127.0.0.1:1".to_string()],
            Some("t".to_string()),
            None,
        );
        let config = Arc::new(crate::config::NodeConfig {
            name: "desktop".to_string(),
            mac: "02:00:00:00:00:01".to_string(),
            broadcast: Some("127.0.0.1".to_string()),
            kubernetes_node: None,
            wake: vec![WakeMethod::WolAgent, WakeMethod::WolUdp],
            ready: None,
            wake_timeout_seconds: 5,
            ready_poll_seconds: 1,
            sleep: None,
        });
        // The agent fails (nothing listening), wol-udp succeeds locally.
        assert!(wake_node(config, &settings).await.is_ok());
    }
}
