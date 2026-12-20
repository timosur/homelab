//! Session claims: the gate a trigger session must pass before it is served.
//!
//! Every accepted TCP session acquires a claim through a [`SessionGate`] so
//! the power coordinator (stage 4) never suspends a node with an active
//! session. Stage 3 ships [`AlwaysAllowGate`]; stage 4 implements the same
//! trait on top of the Kubernetes interlock. Releasing a claim is synchronous
//! and infallible so the session RAII guards can release it on drop,
//! including on task cancellation.

use futures_util::future::BoxFuture;

/// An acquired session claim. Stage 4 will carry the interlock ownership
/// token; stage 3 treats it as opaque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionClaim {
    id: String,
}

impl SessionClaim {
    pub fn new(id: impl Into<String>) -> SessionClaim {
        SessionClaim { id: id.into() }
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Why a session was rejected: the reason is logged, the client sees the
/// configured reject banner.
#[derive(Debug, Clone)]
pub struct Reject(pub String);

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The claim protocol one trigger session must pass.
pub trait SessionGate: Send + Sync + 'static {
    /// Claim a session for `node`. `Err(Reject)` means the connection is
    /// rejected (banner + close); the reason is logged server-side.
    fn acquire(&self, node: &str) -> BoxFuture<'static, Result<SessionClaim, Reject>>;
    /// Drop a claim exactly once: the session ended or went idle.
    fn release(&self, claim: &SessionClaim);
}

/// A gate that never rejects and never counts: the stage-3 default until the
/// Kubernetes interlock lands in stage 4.
#[derive(Debug, Default, Clone, Copy)]
pub struct AlwaysAllowGate;

impl SessionGate for AlwaysAllowGate {
    fn acquire(&self, node: &str) -> BoxFuture<'static, Result<SessionClaim, Reject>> {
        let node = node.to_string();
        Box::pin(async move { Ok(SessionClaim::new(format!("always-allow:{node}"))) })
    }

    fn release(&self, _claim: &SessionClaim) {}
}

#[cfg(test)]
mod tests {
    // Source file: gate.rs. The stage-3 gate is deliberately trivial; these
    // tests pin the contract the TCP trigger relies on (claim identity and
    // the no-op release).
    use super::*;

    #[tokio::test]
    async fn always_allow_grants_a_claim_permitting_the_node() {
        let gate = AlwaysAllowGate;
        let claim = gate.acquire("desktop").await.expect("always allowed");
        assert_eq!(claim.id(), "always-allow:desktop");
        gate.release(&claim);
    }
}
