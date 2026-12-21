# dev-sandbox

Persistent plain-SSH development sandboxes, one per worker node
(`homelab-amd-desktop`, `homelab-gpu`), running as [AgentSandbox](https://sigs.k8s.io/agent-sandbox)
CRs with the Kata runtime class. Each sandbox exposes sshd on the node's
`hostPort` 2222; wol-proxy fronts the nodes with a wake-on-connect TCP
listener (entry ports 2201 = gpu, 2202 = desktop) exposed only through the
home LAN gateway.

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
- `sandbox-desktop.yaml` / `sandbox-gpu.yaml` — one `Sandbox` CR per node,
  pinned with `nodeSelector`, tolerating the worker taints (including the
  `not-ready`/`unreachable` NoExecute taints without a timeout, so the pod
  survives suspend-to-RAM), home on a hostPath directory of the node's
  filesystem (`/home/dev-sandbox/<node>`), sshd host keys on a separate
  hostPath (`/var/lib/dev-sandbox/ssh-host-keys`). Each container requests
  250m CPU / 1Gi and is limited to 4 CPU / 8Gi (node sizes are not recorded in
  the repo; tune after the spike).

## Nested containers (desktop only)

`dev-desktop` runs privileged with `DEV_SANDBOX_CONTAINERS=1`, so Podman,
testcontainers, and kind work inside it (see `images/dev-sandbox/README.md`).
Privilege stays inside the Kata VM only because the node's containerd runs kata
with `privileged_without_host_devices = true`
(`ansible/roles/dark-factory-kata`); never set `privileged` on a node without it.
Container storage is `/srv/dev-sandbox/desktop-containers/storage.img` on the
node. `kubectl exec` into the sandbox does not work; use SSH.

## Storage

- **desktop**: `/home` is the node's dedicated data disk, so the sandbox home
  survives reinstalling the root disk.
- **gpu**: `homelab-gpu` has no managed data disk, so the home directory
  (`/home/dev-sandbox/gpu`) lives on the node's **root disk**. Accepted risk
  for a single-user sandbox: a root-disk reinstall or failure loses that home.
  Keep anything important in git. Revisit if the node gains a data disk.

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
ssh-keyscan -p 2202 -t ed25519 <home-gateway-ip> >> ~/.ssh/known_hosts   # desktop
ssh-keyscan -p 2201 -t ed25519 <home-gateway-ip> >> ~/.ssh/known_hosts   # gpu
```

`known_hosts` entries are keyed `[<ip>]:<port>`, so the two targets on the same
gateway IP keep separate entries. A host-key mismatch warning means the key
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
tracked and the node may suspend under it. Use the entry ports 2201/2202. A
direct LAN connection to `<node-ip>:2222` arrives as `world` and is denied
(verified on rollout).

## Egress

`egress.yaml` limits both sandboxes (and the Podman/kind containers inside them,
which are NATed to the pod IP) to:

- cluster DNS,
- the Kubernetes API on 6443 (kubectl from `dev-desktop`),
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
| 2202 | home gateway listener `ssh-dev-desktop` → wol-proxy Service `dev-sandbox-ssh` | wake-on-connect SSH entry for **homelab-amd-desktop**; wol-proxy proxies to `192.168.2.241:2222` |
| 2222 | sandbox pod `hostPort` on the worker node | kubelet forwards to the sandbox's sshd (container port 22); dialed by wol-proxy; direct LAN access is denied (see bypass paths above) |

Ports 2201/2202 are LAN-only: they are exposed through the home gateway
(`networking/gateways/home/gateway.yaml`, `networking/tcproutes/home/`) and
appear in no Pangolin/Newt or other internet-facing route config. Connecting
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
ssh -p 2202 dev@<home-gateway-ip>   # desktop target
ssh -p 2201 dev@<home-gateway-ip>   # gpu target
```

Host keys are stable per node (see "SSH host keys and `known_hosts`" above), so
keep `StrictHostKeyChecking` at its default and pin the key once.

With herdr, register each target as a saved machine and start remote sessions
against it:

```console
herdr --remote desktop    # homelab-amd-desktop sandbox (port 2202)
herdr --remote gpu        # homelab-gpu sandbox (port 2201)
```

The machine entries behind these names (plain SSH key auth, no proxy auth)
and the exact validated ssh config are recorded here once task 4.2
validation completes from the local machine, RWE machine, and private
MacBook.