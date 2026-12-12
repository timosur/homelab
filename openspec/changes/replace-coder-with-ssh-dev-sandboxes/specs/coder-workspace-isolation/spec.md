# Spec Delta

## REMOVED Requirements

### Requirement: Workspace internal egress isolation
**Reason**: Coder workspace network policies are removed with Coder; the capability governed
pods that no longer exist.
**Migration**: The development sandboxes in `ssh-dev-workspaces` define their own isolation
posture via the Kata runtime boundary; any egress restrictions they need are specified there.

### Requirement: Coder connectivity does not expose shared internal routes
**Reason**: Coder agent gateway routes are removed with Coder.
**Migration**: No replacement route is introduced; the SSH entry point is LAN-only per
`ssh-dev-workspaces`.

### Requirement: Workspace pod isolation baseline
**Reason**: The Coder workspace pod security baseline no longer applies.
**Migration**: Sandboxes run under the Kata runtime class as required by `ssh-dev-workspaces`.

### Requirement: Scoped runtime escape defenses
**Reason**: The seccomp and runtime defenses scoped to Coder workspace pods are removed with
those pods.
**Migration**: Defense against agent-driven escapes moves to the Kata VM boundary used by the
sandboxes in `ssh-dev-workspaces`, matching the Dark Factory posture.

### Requirement: Verified rollout and operational visibility
**Reason**: The rollout verification and monitoring tied to Coder workspace isolation are
removed with Coder.
**Migration**: Operational verification of the SSH entry point and sandbox health is covered by
`ssh-dev-workspaces` validation and the existing monitoring stack.