# Roll out the Rust wol-proxy

The image pin in `apps/wol-proxy/deployment.yaml` and the configuration in
`apps/wol-proxy/configmap.yaml` must change in **one commit**: neither version can read the other's
configuration. Do not merge before the preconditions in step 1 are met.

## 1. Preconditions

1. The image is built from a commit with the admission server and these two fixes. Without them the
   cutover breaks callers:
   - The HTTP trigger forwards `Content-Length`. Otherwise Paperless (Django) sees every upload and
     every JSON write as empty.
   - A `GET` on a `cachedPaths` entry answers from the cache while the node sleeps. Otherwise every
     Open WebUI model list wakes the GPU node and waits for it.
2. The relay host key is in Azure Key Vault as `wol-proxy-relay-known-hosts`. The Python version did
   not check it; the Rust version does, and without it **no node wakes and no HTTP request is
   proxied**. Read the key on the console of `homelab-amd`, not over the network:

   ```bash
   echo "192.168.2.100 $(cut -d' ' -f1,2 /etc/ssh/ssh_host_ed25519_key.pub)"
   ```

   The commit `feat(wol-proxy): lease RBAC and relay host key for the Rust version` can be merged
   early; the Python version ignores it. Then check:

   ```bash
   kubectl -n wol-proxy get externalsecret   # wol-proxy-relay-known-hosts: SecretSynced
   ```

3. Nothing is in flight:

   ```bash
   kubectl -n wol-proxy get cm dark-factory-interlock -o json |
     jq '.metadata.uid, (.data | {epoch, phase, http_active, ssh_active})'
   kubectl -n dark-factory-sandboxes get pods   # none, so no gated pod either
   kubectl -n dark-factory-builds get pods      # none pending or running
   ```

   `phase` must be `idle`, `http_active` and `ssh_active` must be `0`. Write down the UID and `epoch`.
   Close SSH sessions to the dev sandbox. If a counter stays above 0 although nothing is
   connected, stop the Deployment first and then set the counter to `"0"`.
4. Check the Argo CD application. On 2026-12-22 the live `wol-proxy` application had auto-sync
   disabled and the Deployment had 0 replicas, both unlike Git. A sync starts one replica again.

Never delete or rename the ConfigMap `dark-factory-interlock`: the power guards on both hosts pin its
UID and refuse a lower epoch. Argo CD ignores its `/data` (`ignoreDifferences` with
`RespectIgnoreDifferences=true` in `apps/_argocd/dark-factory-wake-app.yaml`), so `owner`, `epoch` and
the new `node.*` and `activity.*` keys survive a sync. Do not sync it with `Replace` or `Force`.

## 2. Cutover commit

1. The image line is pinned to `sha-e22782b`, built from `main` of `timosur/wakeonlan-proxy`. To use a
   newer build, replace it with the tag and digest that the `Build` workflow there published.
2. Validate with the binary of exactly that image:

   ```bash
   kubectl kustomize apps/wol-proxy >/dev/null
   kubectl create --dry-run=client -o json -f apps/wol-proxy/configmap.yaml |
     jq -r '.data["config.yaml"]' > "$TMPDIR/config.yaml"
   docker run --rm -v "$TMPDIR/config.yaml:/c.yaml:ro" <image> validate /c.yaml
   ```

3. Merge, and sync `wol-proxy`. `Recreate` stops the old pod first. Until the new pod is Ready, the
   admission webhooks reject new sandbox pods, and HTTP and SSH are down.

## 3. Verify

```bash
kubectl -n wol-proxy rollout status deploy/wol-proxy
kubectl -n wol-proxy logs deploy/wol-proxy
kubectl -n wol-proxy get lease wol-proxy-coordinator        # holder: the new pod
kubectl -n wol-proxy get cm dark-factory-interlock -o json |
  jq '.metadata.uid, (.data | del(.workspace_records))'
```

The UID is unchanged, `epoch` is higher than before, `node.desktop` and `node.gpu` exist.

```bash
kubectl -n wol-proxy port-forward deploy/wol-proxy 9109 11434 &
curl -s localhost:9109/metrics | grep -E 'accepting|node_phase|wake_failures'
curl -s localhost:11434/api/tags                             # cached; the GPU node stays asleep
```

Then, in this order:

1. Open `docs.timosur.com` and `vinyl.home.timosur.com`: the wake page, then the app. Upload a document
   to Paperless.
2. Send a chat message in Open WebUI, and connect to the dev sandbox over SSH.
3. `wol_proxy_coordinator_accepting` is 1 for each node that is up.
4. The API server reaches the webhook, and the mutation adds the scheduling gate:

   ```bash
   kubectl -n dark-factory-sandboxes run gate-test --image=busybox --dry-run=server -o yaml
   ```

   A policy rejection from the webhook is fine as well. A connection or timeout error is not.
5. Start one Dark Factory task: the desktop wakes, the gate opens, the pod runs.
6. The desktop suspends 5 minutes after its last use and the GPU node 30 minutes after, each on its
   own. `wol_proxy_coordinator_suspends_total` counts it. Both wake again.

## 4. Rollback

1. Check the same ConfigMap: no `node.*` value has the phase `releasing` (otherwise follow "Operator
   recovery" in the
   [wakeonlan-proxy docs](https://github.com/timosur/wakeonlan-proxy/blob/main/docs/configuration.md)), and `http_active` and `ssh_active` are `0`. The Rust
   version never writes these two; Python refuses to start coordinating when one is not 0.
2. Revert the cutover commit (image and configuration together) and sync. Keep the ConfigMap as it is:
   `epoch` is the highest epoch of all nodes, and Python continues above it. Never lower it.
3. The Python config from before the cutover (`91673f3`) lists `homelab-gpu` in `sandboxPool`. The
   existing entries in `workspace_records` name only the desktop, so Python would refuse them and stay
   in `releasing`. Remove `sandboxPool` and the `gpu` entry in `sshTargets` in the revert, or first make
   sure that no existing task will be started again.

A later cutover needs no cleanup: the Rust version continues above the higher epoch.
