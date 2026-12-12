# Tasks

## 1. Spike: Kata sandbox SSH reachability (task zero)

- [ ] 1.1 Create a scratch Kata sandbox on a target worker with sshd and a hostPort; verify an in-cluster client reaches the sshd banner via `<nodeIP>:<hostPort>` (e.g. `nc` from another pod)
- [ ] 1.2 Verify the power path with the scratch sandbox: suspend the node, connect to trigger WoL, and confirm the sandbox is reachable after resume with hostPath home data intact; record findings (fallback: pod-IP discovery) in the change directory

## 2. Sandbox image and manifests

- [ ] 2.1 Build the dev sandbox image (Debian/Ubuntu base, OpenSSH server, git, uv/Python, Node.js, kubectl, Kustomize, Helm, Ansible) with a Dockerfile under `images/`; verify the image builds and sshd starts in a local Kata test
- [ ] 2.2 Add AgentSandbox manifests for `homelab-gpu` and `homelab-amd-desktop` (nodeSelector/tolerations, Kata runtimeClass, hostPort, hostPath home on the node data disk, AuthorizedKeys secret mount) under `apps/`; verify `kustomize build` renders and both sandboxes reach Running with distinct home data
- [ ] 2.3 Provision the user SSH public keys via Secret and document key rotation in the app README; verify key-based login succeeds and password/agent-free fallback is rejected in sshd config

## 3. wol-proxy SSH entry point

- [ ] 3.1 Add SSH node-group configuration (target port, node IP, hostPort) to wol-proxy config loading with validation; verify unit tests cover valid and invalid configs
- [ ] 3.2 Implement the raw TCP listener: bounded wake wait with WoL, byte pipe both ways, and client-visible timeout error; verify unit tests cover wake-then-proxy, unreachable-endpoint timeout, and disconnect
- [ ] 3.3 Extend the interlock with an `ssh_active` counter: claim/fence on connect, release on disconnect, and idle-inactivity suspend through the power guard; verify unit tests cover active-session-blocks-suspend, idle-suspend, and connect-during-suspend fencing

## 4. Exposure and end-to-end validation

- [ ] 4.1 Add home-gateway TCPListener/TCPRoute manifests (one port per target) for the wol-proxy SSH listener; verify the ports are reachable from the LAN and absent from `apps/pangolin-newt/routes.json` and all internet-facing route config
- [ ] 4.2 Validate end-to-end from the local machine, RWE machine, and private MacBook: `herdr --remote` sessions work, a suspended node wakes on connect, and an idle node suspends; record the validated ssh config (`herdr machine` entries) in the app README

## 5. Retire Coder (only after 4.x is validated)

- [ ] 5.1 Copy any worthwhile data out of the Coder workspace volumes into the new sandboxes, then decommission the Coder volumes; verify the data is readable in the sandboxes before volume deletion
- [ ] 5.2 Delete `apps/coder`, its ArgoCD app entry, `networking/httproutes/home/coder*.yaml`, `networking/gateways/home/coder-*`, and `networking/cilium-network-policies/home/coder-*`; verify ArgoCD renders clean with no coder references and no coder routes remain
- [ ] 5.3 Remove the Coder hooks from wol-proxy (`coder_admission.py`, `coder_preflight.py`, `coder_trust.py`, interlock coder fields, related tests); verify the wol-proxy test suite passes with Dark Factory behavior unchanged
- [ ] 5.4 Delete `images/coder-workspace` and the Coder ansible roles/playbooks (`coder-workspace-seccomp` and related); verify ansible lint/playbook syntax and that no repo references to coder remain outside docs/archive
- [ ] 5.5 Update the repo README (architecture, repository structure, and Coder sections) to describe the SSH dev sandboxes; verify no stale Coder mentions remain in active docs

## Workflow follow-up

- Sync the delta specs into main specs and archive the change via the openspec archive workflow once implementation is complete.