//! The SSH client for a node's root-owned power guard (`host/power_guard.py`):
//! the guard fences stale owners by epoch and is the only path to a suspend.

use std::process::Stdio;
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::process::Command;

/// Longer than the guard's own 30 s limit for `systemctl suspend`.
const CALL_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerOp {
    Fence,
    Suspend,
}

impl PowerOp {
    fn name(self) -> &'static str {
        match self {
            PowerOp::Fence => "fence",
            PowerOp::Suspend => "suspend",
        }
    }

    /// The guard phase that confirms the operation.
    fn confirmed_phase(self) -> &'static str {
        match self {
            PowerOp::Fence => "ready",
            PowerOp::Suspend => "suspending",
        }
    }
}

/// Except for `InvalidRequest`, the outcome on the host is unknown.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PowerGuardError {
    #[error("invalid power guard request")]
    InvalidRequest,
    #[error("power guard request timed out")]
    TimedOut,
    #[error("power guard request failed or is unresolved: {0}")]
    Failed(String),
    #[error("invalid power guard response")]
    InvalidResponse,
    #[error("power guard response did not confirm the requested operation")]
    NotConfirmed,
}

pub trait PowerGuard: Send + Sync + 'static {
    fn call(
        &self,
        op: PowerOp,
        epoch: u64,
        owner: &str,
        anchor: &str,
    ) -> BoxFuture<'static, Result<(), PowerGuardError>>;
}

/// The production [`PowerGuard`]: `ssh` with strict host keys, no shell.
pub struct SshPowerGuard {
    host: String,
    user: String,
    key_path: String,
    known_hosts: String,
}

impl SshPowerGuard {
    pub fn new(
        host: String,
        user: String,
        key_path: String,
        known_hosts: String,
    ) -> Result<SshPowerGuard, String> {
        crate::config::validate_ssh_ident(&host, "power guard host")?;
        crate::config::validate_ssh_ident(&user, "power guard user")?;
        for (value, what) in [
            (&key_path, "power guard keyPath"),
            (&known_hosts, "power guard knownHosts"),
        ] {
            if value.is_empty() {
                return Err(format!("{what} must not be empty"));
            }
            crate::config::validate_no_leading_dash(value, what)?;
        }
        Ok(SshPowerGuard {
            host,
            user,
            key_path,
            known_hosts,
        })
    }

    /// The ssh argument list, or `InvalidRequest` when a value does not have
    /// the form the guard accepts (the remote side joins them for a shell).
    fn args(
        &self,
        op: PowerOp,
        epoch: u64,
        owner: &str,
        anchor: &str,
    ) -> Result<Vec<String>, PowerGuardError> {
        let hex = |c: u8| matches!(c, b'0'..=b'9' | b'a'..=b'f');
        if epoch == 0
            || owner.len() != 32
            || !owner.bytes().all(hex)
            || anchor.len() != 36
            || !anchor.bytes().all(|c| hex(c) || c == b'-')
        {
            return Err(PowerGuardError::InvalidRequest);
        }
        let known_hosts = format!("UserKnownHostsFile={}", self.known_hosts);
        let destination = format!("{}@{}", self.user, self.host);
        Ok([
            "-i",
            &self.key_path,
            "-o",
            "BatchMode=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            &known_hosts,
            "-o",
            "ConnectTimeout=10",
            &destination,
            "sudo",
            "-n",
            "/usr/local/sbin/dark-factory-power-guard",
            op.name(),
            &epoch.to_string(),
            owner,
            anchor,
        ]
        .map(str::to_string)
        .to_vec())
    }
}

impl PowerGuard for SshPowerGuard {
    fn call(
        &self,
        op: PowerOp,
        epoch: u64,
        owner: &str,
        anchor: &str,
    ) -> BoxFuture<'static, Result<(), PowerGuardError>> {
        let args = self.args(op, epoch, owner, anchor);
        let expected = serde_json::json!({
            "epoch": epoch,
            "owner": owner,
            "anchor": anchor,
            "phase": op.confirmed_phase(),
        });
        Box::pin(async move {
            let mut command = Command::new("ssh");
            command.args(args?);
            confirm(&run(command, CALL_TIMEOUT).await?, &expected)
        })
    }
}

/// Run `command` and return its stdout. The child is killed when the timeout
/// expires and when the caller drops the future.
async fn run(mut command: Command, timeout: Duration) -> Result<Vec<u8>, PowerGuardError> {
    command.stdin(Stdio::null()).kill_on_drop(true);
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| PowerGuardError::TimedOut)?
        .map_err(|err| PowerGuardError::Failed(err.to_string()))?;
    if !output.status.success() {
        return Err(PowerGuardError::Failed(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

/// The response must be exactly the expected state: no other or extra field.
fn confirm(stdout: &[u8], expected: &serde_json::Value) -> Result<(), PowerGuardError> {
    let state: serde_json::Value =
        serde_json::from_slice(stdout).map_err(|_| PowerGuardError::InvalidResponse)?;
    if state != *expected {
        return Err(PowerGuardError::NotConfirmed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // Ports tests/test_power_client.py.
    use super::*;

    const OWNER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ANCHOR: &str = "12345678-1234-1234-1234-123456789abc";

    fn guard() -> SshPowerGuard {
        new("desktop", "user", "/key", "/known-hosts").unwrap()
    }

    fn new(host: &str, user: &str, key: &str, known: &str) -> Result<SshPowerGuard, String> {
        SshPowerGuard::new(host.into(), user.into(), key.into(), known.into())
    }

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn the_argv_is_exact() {
        for (op, name) in [(PowerOp::Fence, "fence"), (PowerOp::Suspend, "suspend")] {
            assert_eq!(
                guard().args(op, 2, OWNER, ANCHOR).unwrap(),
                [
                    "-i",
                    "/key",
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "IdentitiesOnly=yes",
                    "-o",
                    "StrictHostKeyChecking=yes",
                    "-o",
                    "UserKnownHostsFile=/known-hosts",
                    "-o",
                    "ConnectTimeout=10",
                    "user@desktop",
                    "sudo",
                    "-n",
                    "/usr/local/sbin/dark-factory-power-guard",
                    name,
                    "2",
                    OWNER,
                    ANCHOR,
                ]
            );
        }
    }

    #[tokio::test]
    async fn invalid_requests_never_reach_ssh() {
        let upper = OWNER.to_uppercase();
        let long_owner = format!("{OWNER}a");
        let newline = format!("{}\n", &ANCHOR[1..]);
        for (epoch, owner, anchor) in [
            (0, OWNER, ANCHOR),
            (1, "", ANCHOR),
            (1, upper.as_str(), ANCHOR),
            (1, long_owner.as_str(), ANCHOR),
            (1, OWNER, ""),
            (1, OWNER, &ANCHOR[1..]),
            (1, OWNER, newline.as_str()),
        ] {
            assert_eq!(
                guard().call(PowerOp::Suspend, epoch, owner, anchor).await,
                Err(PowerGuardError::InvalidRequest),
                "{epoch} {owner:?} {anchor:?}"
            );
        }
    }

    #[test]
    fn incomplete_or_hostile_settings_are_rejected() {
        assert!(new("", "user", "/key", "/known").is_err());
        assert!(new("desktop", "", "/key", "/known").is_err());
        assert!(new("desktop", "user", "", "/known").is_err());
        assert!(new("desktop", "user", "/key", "").is_err());
        assert!(new("desktop", "-oProxyCommand=x", "/key", "/known").is_err());
        assert!(new("desktop", "user", "-x", "/known").is_err());
    }

    #[test]
    fn only_the_exact_state_confirms() {
        let expected = serde_json::json!({
            "epoch": 2, "owner": OWNER, "anchor": ANCHOR, "phase": "ready",
        });
        let with = |key: &str, value: serde_json::Value| {
            let mut state = expected.clone();
            state[key] = value;
            confirm(state.to_string().as_bytes(), &expected)
        };
        assert_eq!(with("epoch", 2.into()), Ok(()));
        for (key, value) in [
            ("epoch", 3.into()),
            ("epoch", "2".into()),
            ("owner", "b".into()),
            ("anchor", "b".into()),
            ("phase", "suspending".into()),
            ("extra", 1.into()),
        ] {
            assert_eq!(with(key, value), Err(PowerGuardError::NotConfirmed));
        }
        assert_eq!(
            confirm(b"{}", &expected),
            Err(PowerGuardError::NotConfirmed)
        );
        for garbage in [&b""[..], b"\xff", b"{} trailing"] {
            assert_eq!(
                confirm(garbage, &expected),
                Err(PowerGuardError::InvalidResponse)
            );
        }
    }

    #[tokio::test]
    async fn run_returns_stdout_and_reports_a_failure() {
        let timeout = Duration::from_secs(10);
        assert_eq!(run(sh("echo ok"), timeout).await.unwrap(), b"ok\n");
        let err = run(sh("echo stale epoch >&2; exit 1"), timeout)
            .await
            .unwrap_err();
        assert!(err.to_string().ends_with("stale epoch"), "{err}");
    }

    #[tokio::test]
    async fn the_child_is_killed_on_timeout_and_on_drop() {
        let dir = std::env::temp_dir();
        let short = Duration::from_millis(100);
        for (case, inner) in [("timeout", short), ("drop", CALL_TIMEOUT)] {
            let marker = dir.join(format!("power-guard-{case}-{}", std::process::id()));
            let script = format!("sleep 1; touch '{}'", marker.display());
            // The outer timeout drops the future in the "drop" case.
            let result = tokio::time::timeout(short * 3, run(sh(&script), inner)).await;
            match case {
                "timeout" => assert_eq!(result.unwrap(), Err(PowerGuardError::TimedOut)),
                _ => assert!(result.is_err()),
            }
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert!(!marker.exists(), "the child survived the {case}");
        }
    }
}
