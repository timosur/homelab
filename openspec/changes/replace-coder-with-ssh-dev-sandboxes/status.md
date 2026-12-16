# Implementation status — replace-coder-with-ssh-dev-sandboxes

Date: 2026-12-13. Branch: `feat/ssh-dev-sandboxes` (PR against main).

## Completed and committed

- **Task group 3 (wol-proxy SSH entry point)** — complete:
  validated SSH node-group config (`34bbdd7`), wake-on-connect raw TCP SSH
  listener (`fb341fd`), `ssh_active` interlock counter with idle-inactivity
  suspend (`75144e2`). wol-proxy suite after the review-fix round: 302 passed, 5
  skipped, 208 subtests (run with `uv run --with pytest pytest` from
  `services/wol-proxy`).
- **Manifests (committed, dry-run validated against live CRDs)**:
  - `apps/dev-sandbox/` — namespace, `authorized-keys` ConfigMap, one Sandbox CR
    per worker (Kata, hostPort 2222, hostPath home), ArgoCD app wiring
    (`6a6bdfa`)
  - `apps/wol-proxy/` — `dev-sandbox-ssh` Service, SSH config, envoy ingress
    policy (`17d699a`)
  - `networking/` — home-gateway TCP listeners + TCP routes, ports 2201 (gpu)
    / 2202 (desktop), LAN-only (`b36170b`)
  - `.github/workflows/build-dev-sandbox.yml` — CI image build (`308821c`)
  - `images/dev-sandbox/Dockerfile` — sandbox image (this PR's final commit
    fixes `/run/sshd` ownership for sshd)
- **Offline safety checks**: all touched kustomize overlays render; no
  dev-sandbox or SSH entry ports in `apps/pangolin-newt/routes.json` or any
  internet-facing route config.
- **Diagnostics recorded**: `spike-findings.md` (GPU outage evidence, desktop
  WoL verified working, SSH topology).

## Review-fix round (PR #60)

- **wol-proxy SSH listener** (`ssh.py`): any interlock error (including
  `aiohttp.ClientError`) rejects the client and fails the HTTP gate closed;
  409 conflicts are retried with backoff; the client socket closes
  independently of release; failed releases stay pending and the idle watcher
  retries them; the watcher survives exceptions; resumed traffic after an idle
  release re-acquires the claim before it is forwarded (closing the connection
  if that fails); a client leaving during the wake wait is noticed; wake is
  serialized per target; TCP half-close is honored; shutdown closes sessions
  and releases claims before `wait_closed`.
- **Per-target suspend** (`ssh_activity.py`, `coordinator.py`): the durable
  `ssh_active` counter still fences suspension for the whole interlock (kept as
  one scalar to avoid a ConfigMap schema change), but the sleep decision uses
  in-memory per-target session state: a GPU session does not keep the desktop
  awake and vice versa, and a node waits the 30-minute SSH idle threshold after
  its last session ends. Without per-target state the coordinator falls back to
  the shared counter. Restarting wol-proxy resets the in-memory idle clocks to
  "now" (a full threshold must pass before any SSH-managed node sleeps).
- **Second round**: bytes always pass through the session lock (no forwarding
  while an idle release is in flight; activity during a release re-acquires),
  a cancelled release is treated as unknown rather than retried, permanent
  release errors are dropped after one log line, and the idle watcher
  reconciles the shared `ssh_active` counter with the sessions this proxy
  holds every 10 ticks (safe: only `ssh_acquire`/`ssh_release` write the
  counter, from the single owning proxy, with resourceVersion CAS). Sessions
  that bypass wol-proxy (direct LAN connection to hostPort 2222) are not
  tracked; see `apps/dev-sandbox/README.md`.
- **Image/manifests**: no baked-in SSH host keys (stable per-node key on a
  hostPath, asserted in CI); NoExecute not-ready/unreachable tolerations;
  resource limits; dev-sandbox ingress CiliumNetworkPolicy; named wol-proxy SSH
  ports; authorized keys ship as a ConfigMap.
- `gateway.networking.k8s.io/v1` TCPRoute is correct: `gateway-helm` 1.9.3 and 1.10.0
  bundles Gateway API v1.6.1 experimental CRDs where `tcproutes` serves `v1`
  (storage) and `v1alpha2`.
- **Not yet verified** (need live nodes/CI): Cilium hostPort policy identity for
  `allow-ingress-from-wol-proxy` (spike 4.1), the host-key CI step, Python 3.14
  (production image) behavior of the listener shutdown path.

## Blocked — worker nodes unavailable

Both target nodes are currently unavailable, so nothing node-dependent was
verified:

- `homelab-gpu`: down since 09:25 UTC 2026-12-12; WoL unresponsive (multiple
  magic packets, ARP INCOMPLETE, no ping from laptop or relay). Needs physical
  intervention; user is handling.
- `homelab-amd-desktop`: WoL wake verified working earlier, but the node
  repeatedly re-suspends because the sandbox pool can never reach ready while
  the GPU is dead (see wake-storm note below).

Blocked tasks: 1.1, 1.2 (spike verification), 2.2 (sandboxes Running), 2.3
(live key login), 4.1 (LAN reachability), 4.2 (herdr E2E from local/RWE/MacBook).
Task group 5 (retire Coder) is parked by design until 4.2 passes.

## Known issues to resolve before merge/deploy

1. **Image build verified via CI, not locally.** Local `docker build` attempts
   stalled or tripped the Dockerfile's intentional `test "$TARGETARCH" =
amd64` guard on this Apple Silicon host (pinned kubectl/kustomize/helm
   downloads are amd64-only; target nodes are amd64). The committed CI
   workflow builds the image on `pull_request` and `push: main` (ubuntu-latest,
   amd64), so the PR run is the build verification path. The image has not
   been pushed yet.
2. **wol-proxy wake storm (independent of this change).** With `homelab-gpu`
   NotReady, the sandbox pool can never reach ready; a latched
   `_wake_requested` flag (set by earlier desktop-proxy traffic) makes the
   coordinator re-send WoL to BOTH pool workers every ~15s indefinitely.
   Clearing requires GPU recovery, a wol-proxy restart, or temporarily
   shrinking `sandboxPool.workers` to the desktop node.
3. **Nothing is applied to the live cluster.** All manifests are dry-run only;
   deployment happens via ArgoCD once this PR merges. The SSH listeners are
   inert until wol-proxy is deployed with the new config.

## Post-merge rollout (images are not pinned yet)

See tasks.md group 6. In short: after the merge, pin the new wol-proxy
`sha-<commit>@sha256:<digest>` in `apps/wol-proxy/deployment.yaml` (it still
pins `sha-40013b9`, which ignores `sshTargets`), pin the dev-sandbox
`sha-<commit>@sha256:<digest>` in both sandbox manifests instead of `:latest`,
and check that the Deployment and both Sandboxes roll out. The `dev-sandbox`
ArgoCD app is **manual-sync** (no `automated` policy) so `:latest` never
deploys on merge; re-enable automated sync (prune + selfHeal) in
`apps/_argocd/dev-sandbox-app.yaml` together with the digest pin. Images
publish only from `main` pushes, so no digest exists before the merge.

## Next steps

1. Recover `homelab-gpu` physically (user).
2. Run the task-zero spike on `homelab-amd-desktop` (tasks 1.1–1.2), then
   verify 2.2/2.3 there; GPU items stay UNVERIFIED until the node returns.
3. Complete 4.1/4.2 validation from the three LAN machines, then execute
   task group 5 (Coder retirement) and archive the change.