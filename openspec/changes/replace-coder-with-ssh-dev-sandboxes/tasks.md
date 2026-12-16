# Tasks

## 1. Spike: Kata sandbox SSH reachability (task zero)

- [ ] 1.1 Create a scratch Kata sandbox on a target worker with sshd and a hostPort; verify an in-cluster client reaches the sshd banner via `<nodeIP>:<hostPort>` (e.g. `nc` from another pod)
- [ ] 1.2 Verify the power path with the scratch sandbox: suspend the node, connect to trigger WoL, and confirm the sandbox is reachable after resume with hostPath home data intact; record findings (fallback: pod-IP discovery) in the change directory

## 2. Sandbox image and manifests

- [ ] 2.1 Build the dev sandbox image (Debian/Ubuntu base, OpenSSH server, git, uv/Python, Node.js, kubectl, Kustomize, Helm, Ansible) with a Dockerfile under `images/`; verify the image builds and sshd starts in a local Kata test
- [ ] 2.2 Add AgentSandbox manifests for `homelab-gpu` and `homelab-amd-desktop` (nodeSelector/tolerations, Kata runtimeClass, hostPort, hostPath home on the node data disk, AuthorizedKeys secret mount) under `apps/`; verify `kustomize build` renders and both sandboxes reach Running with distinct home data
- [ ] 2.3 Provision the user SSH public keys via ConfigMap and document key rotation in the app README; verify key-based login succeeds and password/agent-free fallback is rejected in sshd config

## 3. wol-proxy SSH entry point

- [x] 3.1 Add SSH node-group configuration (target port, node IP, hostPort) to wol-proxy config loading with validation; verify unit tests cover valid and invalid configs
- [x] 3.2 Implement the raw TCP listener: bounded wake wait with WoL, byte pipe both ways, and client-visible timeout error; verify unit tests cover wake-then-proxy, unreachable-endpoint timeout, and disconnect
- [x] 3.3 Extend the interlock with an `ssh_active` counter: claim/fence on connect, release on disconnect, and idle-inactivity suspend through the power guard; verify unit tests cover active-session-blocks-suspend, idle-suspend, and connect-during-suspend fencing
  - Coordinator-level coverage of idle SSH target → power-guard fence + suspend:
    `tests/test_ssh_power.py` (`SingleNodeSshTests`, `PoolSshTests`), including per-target
    blocking, the 30-minute SSH idle threshold after the last session, and shared-counter
    fallback (`PoolWithoutTrackerTests`); fencing on connect: `tests/test_interlock.py`.

## 4. Exposure and end-to-end validation

- [ ] 4.1 Add home-gateway TCPListener/TCPRoute manifests (one port per target) for the wol-proxy SSH listener; verify the ports are reachable from the LAN and absent from `apps/pangolin-newt/routes.json` and all internet-facing route config
- [ ] 4.2 Validate end-to-end from the local machine, RWE machine, and private MacBook: `herdr --remote` sessions work, a suspended node wakes on connect, and an idle node suspends; record the validated ssh config (`herdr machine` entries) in the app README

## 5. Retire Coder (only after 4.x is validated)

- [ ] 5.1 Copy any worthwhile data out of the Coder workspace volumes into the new sandboxes, then decommission the Coder volumes; verify the data is readable in the sandboxes before volume deletion
- [ ] 5.2 Delete `apps/coder`, its ArgoCD app entry, `networking/httproutes/home/coder*.yaml`, `networking/gateways/home/coder-*`, and `networking/cilium-network-policies/home/coder-*`; verify ArgoCD renders clean with no coder references and no coder routes remain
- [ ] 5.3 Remove the Coder hooks from wol-proxy (`coder_admission.py`, `coder_preflight.py`, `coder_trust.py`, interlock coder fields, related tests); verify the wol-proxy test suite passes with Dark Factory behavior unchanged
- [ ] 5.4 Delete `images/coder-workspace` and the Coder ansible roles/playbooks (`coder-workspace-seccomp` and related); verify ansible lint/playbook syntax and that no repo references to coder remain outside docs/archive
- [ ] 5.5 Update the repo README (architecture, repository structure, and Coder sections) to describe the SSH dev sandboxes; verify no stale Coder mentions remain in active docs

## 6. Post-merge rollout (images are not pinned yet)

The wol-proxy Deployment still pins `sha-40013b9`, which predates the SSH listeners (it ignores
`sshTargets`), and the dev-sandbox manifests use `:latest`. Images publish only on `push` to
`main` (`build-wol-proxy.yml`, `build-dev-sandbox.yml`); PR runs build and test but never push,
so no digest exists until the merge.

- [ ] 6.1 After merge, take the `sha-<commit>@sha256:<digest>` the `build-wol-proxy.yml` main run publishes and pin it in `apps/wol-proxy/deployment.yaml` (replace the `sha-40013b9@…` line and its TODO); verify the Deployment rolls out (`Recreate` strategy) and the pod logs show both `SSH listener on :2201/:2202` lines
- [ ] 6.2 Take the immutable reference from the `build-dev-sandbox.yml` main-run step summary and pin it in `apps/dev-sandbox/sandbox-desktop.yaml` and `sandbox-gpu.yaml` instead of `:latest` (remove the TODOs); sync the `dev-sandbox` ArgoCD app manually and verify both Sandboxes roll out and pods reach Running on their nodes
- [ ] 6.2a In the same change as the pin, re-enable `syncPolicy.automated` (prune + selfHeal) in `apps/_argocd/dev-sandbox-app.yaml` and remove its comment; it is manual-sync until then so `:latest` never deploys by auto-sync
- [ ] 6.3 Confirm the first sandbox start created `/var/lib/dev-sandbox/ssh-host-keys/ssh_host_ed25519_key` on each node and pin each node's host key in the clients' `known_hosts` (see `apps/dev-sandbox/README.md`)

## Workflow follow-up

- Sync the delta specs into main specs and archive the change via the openspec archive workflow once implementation is complete.