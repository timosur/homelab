# Spec Delta

> **STATUS: PENDING TASK GROUP 5 — NOT YET EFFECTIVE.** Coder is still deployed. The removals
> below apply only when task group 5 ("Retire Coder") runs, which is parked until task 4.2
> validates the SSH sandboxes from all three devices. Do not sync this delta into the main
> specs or archive the change before then.

## REMOVED Requirements

### Requirement: Private authenticated Coder access
**Reason**: Coder is retired; the user is the single consumer and prefers plain SSH over the
Coder control plane, OIDC flow, and proxy authentication.
**Migration**: Access moves to plain SSH keys through wol-proxy's LAN-only entry point,
specified by `ssh-dev-workspaces`.

### Requirement: Managed Coder persistence and secrets
**Reason**: The Coder control plane and its dedicated database are removed.
**Migration**: No replacement control plane exists; sandbox SSH public keys are provisioned in a
Kubernetes ConfigMap per `ssh-dev-workspaces`.

### Requirement: Persistent desktop development workspace
**Reason**: Per-member Coder workspaces on Kubernetes with Synology ReadWriteOnce volumes are
replaced by one persistent Kata sandbox per worker on node-local storage.
**Migration**: Development home data moves to the node-local sandboxes defined by
`ssh-dev-workspaces`; any data worth keeping is copied out before the Coder volumes are
decommissioned.

### Requirement: Zed-compatible workspace access
**Reason**: The Coder SSH proxy is the access mechanism being removed because it is not plain
SSH.
**Migration**: Editors and herdr connect directly to the sandbox SSH entry points per
`ssh-dev-workspaces`.

### Requirement: Workspace development environment and bootstrap
**Reason**: The Coder template, external authentication, and dotfiles integration are removed
with Coder.
**Migration**: The sandbox image and home bootstrap defined by `ssh-dev-workspaces` provide the
development environment.

### Requirement: Demand-woken workspace lifecycle
**Reason**: Coder workspace start/stop coordination is removed; demand-driven power is no
longer mediated by Coder.
**Migration**: Wake-on-connect and idle suspend are handled by wol-proxy and the power guard
per `ssh-dev-workspaces`, which also preserves the existing protections for other workloads.