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
- `authorized-keys.yaml` — Secret with the user's SSH public keys, mounted at
  `/etc/ssh/authorized_keys/authorized_keys` inside the sandbox (public-key
  auth only; passwords and root login are disabled in the image).
- `sandbox-desktop.yaml` / `sandbox-gpu.yaml` — one `Sandbox` CR per node,
  pinned with `nodeSelector`, tolerating the worker taints, home on a
  hostPath directory of the node's filesystem
  (`/home/dev-sandbox/<node>`).

## SSH keys and rotation

Clients authenticate with SSH public keys only. To add or rotate a key:

1. Append the key (one line, `ssh-rsa ...`/`ssh-ed25519 ...` format) to
   `authorized_keys` in `authorized-keys.yaml`.
2. Commit and let ArgoCD sync (or `kubectl apply -k apps/dev-sandbox`).
3. New connections pick the key up immediately; existing sessions are
   unaffected. To revoke, delete the line the same way.

Sandbox host keys are generated per sandbox start (ephemeral): connect with
`StrictHostKeyChecking=accept-new` (or update the host key after a sandbox
recreation).

## Port map

| Port | Where | Purpose |
| --- | --- | --- |
| 2201 | home gateway listener `ssh-dev-gpu` → wol-proxy Service `dev-sandbox-ssh` | wake-on-connect SSH entry for **homelab-gpu**; wol-proxy proxies to `192.168.2.47:2222` |
| 2202 | home gateway listener `ssh-dev-desktop` → wol-proxy Service `dev-sandbox-ssh` | wake-on-connect SSH entry for **homelab-amd-desktop**; wol-proxy proxies to `192.168.2.241:2222` |
| 2222 | sandbox pod `hostPort` on the worker node | kubelet forwards to the sandbox's sshd (container port 22); dialed only by wol-proxy |

Ports 2201/2202 are LAN-only: they are exposed through the home gateway
(`networking/gateways/home/gateway.yaml`, `networking/tcproutes/home/`) and
appear in no Pangolin/Newt or other internet-facing route config. Connecting
wakes a suspended node and keeps it awake while the session is active; the
node re-suspends after 30 minutes of session inactivity (wol-proxy
`idleTimeoutMinutes`).

## Client access and herdr usage (validated entries only after 4.2)

From a LAN machine, once the worker node is awake and the sandbox is Running:

```console
ssh -p 2202 dev@<home-gateway-ip>   # desktop target
ssh -p 2201 dev@<home-gateway-ip>   # gpu target
```

Sandbox host keys are regenerated on each sandbox start, so clients need
`StrictHostKeyChecking=accept-new` (or must update the host key after a
recreation).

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