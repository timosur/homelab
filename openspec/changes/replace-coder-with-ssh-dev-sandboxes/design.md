# Design

## Context

See proposal.md — Why. Constraints that shape the approach:

- The cluster already runs the kubernetes-sigs agent-sandbox controller (`apps/agent-sandbox`,
  v1.0.9) and Dark Factory uses Kata sandboxes with a proven wake/suspend loop
  (`services/wol-proxy`: WoL packets, power-guard SSH client, interlock ConfigMap, node-group
  config with WoL MACs and suspend hosts).
- Home ingress is Envoy Gateway behind the LAN gateway; Cilium provides Gateway API and L2
  announcements. Internet exposure is Pangolin/Newt and must not grow.
- `homelab-amd` (control plane) is always on; `homelab-gpu` and `homelab-amd-desktop` are
  demand-powered. Nodes mount `/home` from a dedicated disk (ansible `home-mount` role).
- Consumers: the user's local machine, RWE machine, and private MacBook, all LAN-only, using
  `herdr --remote <ssh-target>` with saved machines (plain SSH keys, no proxy auth).

## Goals / Non-Goals

**Goals:**

- One persistent dev sandbox per target node, Kata-isolated, plain-SSH reachable, wake-on-
  connect, idle-suspend, LAN-only.
- Reuse wol-proxy's existing wake/power primitives instead of building a parallel power system.
- Remove Coder completely, including its hooks inside wol-proxy.

**Non-Goals:**

- Multi-user support or per-user isolation (single user by decision).
- Any internet-facing access path; no new VPN/Tailscale.
- Changing Dark Factory's sandbox pool, wake, or interlock behavior beyond dropping Coder
  reservation fields.
- ARM worker changes.

## Decisions

### 1. Sandbox substrate: AgentSandbox CR + Kata runtime class
One `Sandbox` per target node, pinned with nodeSelector/tolerations, Kata runtime class like
Dark Factory. Alternatives: sshd directly on the host (rejected: herdr runs AI agents; the VM
boundary is the point), or a bare pod with sshd (rejected: no escape defense, and the user
explicitly asked for Kata).

### 2. SSH backend endpoint: node IP + hostPort into the sandbox
wol-proxy dials `<nodeIP>:<hostPort>`; kubelet routes hostPort traffic to the sandbox's sshd.
The target is stable and needs no API discovery. Alternatives: dial the sandbox pod IP
(rejected: dynamic, needs watch/discovery logic), NodePort (rejected: exposed on every node,
wider blast radius than needed). Kata + hostPort + sshd is the one unproven combination, so it
is task zero (spike before any manifests are committed).

### 3. Entry point: raw TCP listener in wol-proxy, exposed via home-gateway TCPRoute
wol-proxy gains an asyncio TCP listener (it is already an asyncio/aiohttp service). Each
configured node group owns one port (e.g. 2201 → gpu, 2202 → desktop — port-per-target, decided
with the user). The listener: claim interlock (ssh_active++, fences pending suspend), send WoL
if needed, wait for `<nodeIP>:<hostPort>` with a bounded timeout, then pipe bytes both ways;
release the counter on disconnect. Exposure is a Cilium Gateway API TCPRoute/TCPListener per
port on the existing home gateway, keeping ingress GitOps-consistent. Alternatives:
LoadBalancer service with L2 announcement (extra IP, less consistent), a standalone listener
on homelab-amd (new component, duplicates wol-proxy knowledge), PROXY-protocol/target
negotiation on one port (rejected: TCP can't inspect SSH; port-per-target is simpler and was
chosen by the user).

### 4. Auth: user SSH public keys in a Kubernetes ConfigMap mounted as authorized_keys
Single-user: per-device public keys go into one ConfigMap; private keys never leave the laptops.
The values are public keys (not sensitive), so a ConfigMap is used (owner decision); it must
only ever hold public keys, never private keys or other credentials. Alternatives: a Secret
(rejected: nothing here is secret, and it would suggest otherwise), Certs/OIDC (explicitly
out).

### 5. Storage: hostPath directory on the node's data disk
Each sandbox mounts a dedicated directory on the node's existing `/home` data disk (survives
reboots, kured, and sandbox recreation; no PV lifecycle to manage for a single user). Alternatives:
Local PV (more k8s-correct, more moving parts), Synology RWO volumes (network dependency at
boot, slow wake path, and the user chose local storage).

### 6. Power: suspend-to-RAM via the existing power guard; interlock gains ssh_active
Extension of the current interlock ConfigMap state (`http_active` → also `ssh_active`), reusing
fence/suspend through the desktop/gpu power guards. Idle detection is connection-inactivity
based (no bytes on a proxied session for the idle threshold, default 30 minutes matching the
old Coder model), because herdr may hold long-lived connections. Suspend-to-RAM preserves the
Kata VM's memory, so sessions survive; full power-off (ansible `power-off.yml`) remains the
cold path where process state is lost but disk data is not.

### 7. Coder removal is a separate, later commit series
Sandbox + wol-proxy SSH path land first and are validated side-by-side with Coder still
running; only after herdr works from all three devices do the Coder apps, routes, netpols,
image, ansible roles, and wol-proxy coder hooks get deleted. This keeps a working fallback
until the replacement is proven.

## Risks / Trade-offs

- [Kata + hostPort + sshd unproven together] → Task-zero spike on a scratch sandbox before any
  committed manifests; fallback is dialing the pod IP discovered via the API.
- [herdr's long-lived connections could pin a node awake forever] → Inactivity-based idle
  detection (bytes, not connection presence); a stalled herdr server can still be stopped via
  `herdr server stop`, and the interlock fence protects against suspend races.
- [Bounded wake wait too short on cold boot (post power-off, cluster must recreate the
  sandbox)] → Wait budget generous for the cold path; client-visible error after timeout rather
  than an indefinite hang.
- [home gateway becomes the single SSH dependency] → Accepted: LAN-only design; if the gateway
  is down, nothing else is reachable anyway.
- [hostPath storage has no PV semantics (quota, snapshots)] → Accepted for single-user local
  dev; Synology backups of the data disk already cover the disk itself.
- [Git operations from sandboxes lose Coder's GitHub external auth] → Credentials/bootstrapping
  handled in the sandbox home (see Open Questions); no credential in committed manifests.

## Migration Plan

1. Spike (task zero): scratch Kata sandbox on a worker with sshd + hostPort; verify
   in-cluster TCP reachability, wake-from-suspend, and home persistence.
2. Build sandbox image and AgentSandbox manifests; deploy alongside running Coder.
3. Extend wol-proxy: SSH TCP listener, ssh_active interlock counter, config for node-group
   ports; gate behind config so Dark Factory behavior is unchanged when disabled.
4. Add home-gateway TCP listeners/routes; validate `herdr --remote` from local, RWE, and
   MacBook.
5. Delete Coder: `apps/coder`, gateway routes/netpols, `images/coder-workspace`,
   coder ansible roles/playbooks, wol-proxy coder hooks and interlock fields; copy any
   worthwhile data out of Coder volumes before decommissioning them.
6. Rollback before step 5 is a git revert of steps 2–4; after step 5, restoring Coder means
   reverting the removal commits (volumes must still exist or be rebuilt).

## Open Questions

- Git credential story inside sandboxes (deploy key per node vs. user-managed `gh` auth in the
  sandbox home) — affects only bootstrap scripts, not the specs or task breakdown.
- Final port numbers and hostnames for the two targets (e.g. `gpu.dev.home.timosur.com:2201`).
- Exact idle threshold; default 30 minutes unless the user wants shorter.