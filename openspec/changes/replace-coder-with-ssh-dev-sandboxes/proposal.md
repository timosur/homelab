# Proposal

## Why

Coder's SSH access requires its own CLI/proxy authentication flow, but the herdr app only
supports plain SSH with keys. As the single user of the lab, the Coder control plane, its OIDC
flow, and per-member workspace machinery add operational weight without benefit. A plain-SSH
development sandbox per worker — woken on demand and suspended when idle — removes that weight
while keeping the demand-powered GPU and desktop workers.

## What Changes

- Add a persistent development sandbox on each of `homelab-gpu` and `homelab-amd-desktop`:
  one AgentSandbox per node, Kata runtime class (as Dark Factory uses), sshd, and its home
  directory on node-local storage. Authorized public keys come from a ConfigMap; no other auth.
- Extend wol-proxy with a LAN-only SSH entry point: a raw TCP listener with port-per-target
  routing (one port per node group). On connection it sends the WoL magic packet, waits for
  the node's sandbox endpoint, then proxies bytes; SSH authentication stays end-to-end keys.
- Extend the wol-proxy power interlock with an SSH-active counter so a node suspends only
  when no SSH session is open, reusing the existing power-guard fence/suspend flow.
- Expose the SSH entry ports only through the home (LAN) gateway; no Pangolin or other
  internet-facing route is added.
- **BREAKING** Remove the Coder development workspace capability: delete `apps/coder`, its
  gateway routes and network policies, the Coder admission/preflight/trust hooks in wol-proxy,
  and the Coder workspace image. Retire the `coder-dev-workspaces` and
  `coder-workspace-isolation` capabilities.
- Keep wol-proxy, Dark Factory wake/interlock, and Pangolin exposure unchanged for everything
  except Coder.

## Capabilities

### New Capabilities

- `ssh-dev-workspaces`: Persistent, single-user Kata development sandboxes (one per GPU and
  desktop worker, node-local storage) reachable over plain SSH keys through wol-proxy's
  wake-on-connect LAN entry point, with demand-driven WoL wake and idle suspend.

### Modified Capabilities

- `coder-dev-workspaces`: Removed in full — Coder is retired; its requirements are superseded
  by `ssh-dev-workspaces`.
- `coder-workspace-isolation`: Removed in full — Coder workspace egress isolation and
  container-escape defenses no longer apply; the new sandbox's isolation posture is defined by
  `ssh-dev-workspaces`.

## Impact

- `services/wol-proxy`: new SSH TCP proxy listener and config (port-per-target node groups);
  interlock gains an SSH-active counter; removal of `coder_admission.py`, `coder_preflight.py`,
  `coder_trust.py` and their wiring; tests updated.
- `apps/coder`, `networking/httproutes/home/coder*.yaml`, `networking/gateways/home/coder-*`,
  `networking/cilium-network-policies/home/coder-*`, `images/coder-workspace`: deleted; a new
  dev-sandbox app (AgentSandbox manifests + SSH public-key ConfigMap) and home-gateway TCP routes are
  added.
- `ansible`: worker configuration for the sandbox host endpoint (e.g. hostPort/sshd exposure),
  reusing the existing `wakeonlan` and power-guard roles; Coder-specific playbooks/roles
  (e.g. `coder-workspace-seccomp`) become obsolete.
- `apps/dark-factory-wake` / interlock config: Coder reservation fields removed.
- Consumers: local machine, RWE machine, and private MacBook connect via `herdr --remote` with
  saved SSH machines; all three are LAN-only consumers by design.