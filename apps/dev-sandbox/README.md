# dev-sandbox

One persistent plain-SSH development sandbox, `dev-gpu` on `homelab-gpu`,
running as an [AgentSandbox](https://sigs.k8s.io/agent-sandbox) CR with the
`kata-dev-sandbox` runtime class. It exposes sshd on the node's `hostPort` 2222;
wol-proxy fronts the node with a wake-on-connect TCP listener (entry port 2201)
exposed only through the home LAN gateway.

The former `dev-desktop` sandbox on `homelab-amd-desktop` was removed on
2026-12-22: that node's data disk (`sda`) fails SMART, and its SSD half (`/srv`,
54 GB) was too small. `homelab-amd-desktop` now runs only Dark Factory
sandboxes; `homelab-gpu` runs only the dev sandbox (it has no
`dark-factory.home.timosur.com/sandbox-worker` label). wol-proxy keeps both
nodes in its sandbox pool so it can own the GPU node's power; see
`apps/wol-proxy/configmap.yaml`.

Design and rollout status:
`openspec/changes/replace-coder-with-ssh-dev-sandboxes/`. The GPU sandbox and
the whole SSH path are **UNVERIFIED** while both worker nodes are unreachable
(see `spike-findings.md` in the change directory).

## Layout

- `namespace.yaml` — the `dev-sandbox` namespace.
- `authorized-keys.yaml` — ConfigMap with the user's SSH **public** keys
  (never private keys or credentials), mounted at
  `/etc/ssh/authorized_keys/authorized_keys` inside the sandbox (public-key
  auth only; passwords and root login are disabled in the image).
- `sandbox-gpu.yaml` — the `Sandbox` CR,
  pinned with `nodeSelector`, tolerating the worker taints (including the
  `not-ready`/`unreachable` NoExecute taints without a timeout, so the pod
  survives suspend-to-RAM), home on a hostPath directory of the node's
  filesystem (`/home/dev-sandbox/gpu`), sshd host keys on a separate
  hostPath (`/var/lib/dev-sandbox/ssh-host-keys`).
- `runtime-class.yaml` — `kata-dev-sandbox`: Kata without the Dark Factory
  sandbox-worker nodeSelector.
- `rbac.yaml` — cluster-admin ServiceAccount for kubectl in the sandbox.

## Nested containers

`dev-gpu` runs privileged with `DEV_SANDBOX_CONTAINERS=1`, so Podman,
testcontainers, and kind work inside it (see `images/dev-sandbox/README.md`).
Privilege stays inside the Kata VM only because the node's containerd runs kata
with `privileged_without_host_devices = true`
(`ansible/roles/dark-factory-kata`); never set `privileged` on a node without it.
Container storage is `/home/dev-sandbox/gpu-containers/storage.img` on the
node. `kubectl exec` into the sandbox does not work; use SSH.

## Storage

`homelab-gpu` mounts a separate SanDisk 500 GB SSD (`sdb`) at `/home`, set up by
the OS installer (not ansible-managed), so the sandbox home
(`/home/dev-sandbox/gpu`), linuxbrew and container storage survive reinstalling
the root disk. Keep anything important in git anyway.

## SSH keys and rotation

Clients authenticate with SSH public keys only. To add or rotate a key:

1. Append the key (one line, `ssh-rsa ...`/`ssh-ed25519 ...` format) to
   `authorized_keys` in `authorized-keys.yaml`.
2. Commit and let ArgoCD sync (or `kubectl apply -k apps/dev-sandbox`).
3. New connections pick the key up immediately; existing sessions are
   unaffected. To revoke, delete the line the same way.

## SSH host keys and `known_hosts`

The image ships **no** host keys (a public image must not share one identity
across sandboxes). On first start the entrypoint generates an ed25519 host key
into `/etc/ssh/host-keys`, a per-node hostPath
(`/var/lib/dev-sandbox/ssh-host-keys`). The key is therefore stable across
sandbox restarts, image upgrades, and node suspend/reboot, and different for
each node. It changes only if that directory is deleted on the node.

Pin it once per target and keep strict checking on. After the first reachable
start, read the key through the entry port and verify it against the node
(`ssh-keygen -lf /var/lib/dev-sandbox/ssh-host-keys/ssh_host_ed25519_key.pub`
on the worker) before trusting it:

```console
ssh-keyscan -p 2201 -t ed25519 <home-gateway-ip> >> ~/.ssh/known_hosts
```

A host-key mismatch warning means the key
directory was recreated or something is impersonating the node: investigate
before removing the old entry.

## Network policy and bypass paths

`allow-ingress-from-wol-proxy.yaml` allows the wol-proxy pods to reach sshd
(port 22 behind hostPort 2222). Because wol-proxy dials the node IP, Cilium
masquerades the connection to homelab-amd's node IP, and it arrives with the
`kube-apiserver` entity (homelab-amd is the control-plane node), so the policy
also admits that entity on port 22. It is **not** an exclusive allow-list: the
cluster-wide `default-deny-ingress` policy already admits the `host` entity
(kubelet probes and node-originated traffic), pods of the same namespace, and
the Envoy gateway namespace, and Cilium allow rules add up. Only wol-proxy
sessions are counted by the power interlock, so an SSH connection that bypasses
wol-proxy (for example a direct LAN connection to `<node-ip>:2222`, if the node
and CNI let it through, or a connection originating on the node itself) is not
tracked and the node may suspend under it. Use the entry port 2201. A
direct LAN connection to `<node-ip>:2222` arrives as `world` and is denied
(verified on rollout).

## Egress

`egress.yaml` limits the sandbox (and the Podman/kind containers inside them,
which are NATed to the pod IP) to:

- cluster DNS,
- the Kubernetes API on 6443 (kubectl from `dev-gpu`),
- the intranet gateway on 10443 (`vault`, `atuin`, `atuin-ai.home.timosur.com`),
- agentgateway on 443 (`inference.ai`, `mcp.ai.home.timosur.com`),
- the internet on any port, excluding 10/8, 100.64/10 (Tailscale), 169.254/16,
  172.16/12 and 192.168/16.

Everything else is denied: the router and other LAN devices, the nodes' SSH and
kubelet, and other cluster services. A new home service the sandbox needs gets
its own `toEndpoints` rule (`*.home.timosur.com` resolves to a LoadBalancer IP,
which Cilium translates to the backend pods, so a CIDR rule would not match).
Ansible from inside the sandbox cannot reach the nodes.

## Port map

| Port | Where | Purpose |
| --- | --- | --- |
| 2201 | home gateway listener `ssh-dev-gpu` → wol-proxy Service `dev-sandbox-ssh` | wake-on-connect SSH entry for **homelab-gpu**; wol-proxy proxies to `192.168.2.47:2222` |
| 2222 | sandbox pod `hostPort` on the worker node | kubelet forwards to the sandbox's sshd (container port 22); dialed by wol-proxy; direct LAN access is denied (see bypass paths above) |

Port 2201 is LAN-only: it is exposed through the home gateway
(`networking/gateways/home/gateway.yaml`, `networking/tcproutes/home/`) and
appears in no Pangolin/Newt or other internet-facing route config. Connecting
wakes a suspended node and keeps it awake while a session is active. Each
target is tracked on its own: a session on the GPU target does not keep the
desktop awake, and vice versa. A node re-suspends 30 minutes after its last
session ends or goes idle (wol-proxy `idleTimeoutMinutes`).

Idleness is **byte-based in both directions**, so SSH keepalives
(`ServerAliveInterval`, `ClientAliveInterval`, herdr heartbeats) count as
activity and keep the node awake for as long as they flow. Disable keepalives,
or end the session, if you want the node to sleep. After an idle release the
connection stays open; the next byte re-acquires the claim before it is
forwarded, and the connection is closed if the node is suspending.

## Client access and herdr usage (validated entries only after 4.2)

From a LAN machine, once the worker node is awake and the sandbox is Running:

```console
ssh -p 2201 dev@<home-gateway-ip>   # gpu target
```

Host keys are stable per node (see "SSH host keys and `known_hosts`" above), so
keep `StrictHostKeyChecking` at its default and pin the key once.

With herdr, register each target as a saved machine and start remote sessions
against it:

```console
herdr --remote gpu        # homelab-gpu sandbox (port 2201)
```

The machine entries behind these names (plain SSH key auth, no proxy auth)
and the exact validated ssh config are recorded here once task 4.2
validation completes from the local machine, RWE machine, and private
MacBook.