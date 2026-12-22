# wol-proxy (Rust)

Wake-on-LAN proxy that wakes sleeping nodes on demand. One binary, four
subcommands:

- `wol-proxy serve --config <path>` — run the service.
- `wol-proxy agent --config <path>` — run the hostNetwork WoL relay.
- `wol-proxy validate <path>` — parse and validate a configuration file.
- `wol-proxy wake <node> --config <path>` — wake one configured node.

## Build and test

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Configuration

The configuration is versioned (`apiVersion: wol-proxy.io/v1alpha1`) and fully
generic: node names, MACs, broadcast addresses, wake endpoints and timeouts all
come from the file. See `examples/config.yaml` for a complete example and
`examples/invalid-duplicate-port.yaml` for a configuration that must be
rejected.

### Wake methods

Methods are tried in configured order until one succeeds:

- `wol-udp` — send the magic packet as UDP from this process to the node's
  broadcast address, port 9.
- `wol-agent` — call a `wol-proxy agent` over HTTP(S) with a bearer token; the
  agent sends the UDP packet from its own network position. Requires
  `agent.urls` and a bearer token (`agent.token` or `agent.tokenFile`). The
  agent server binds the explicit `agent.listen` address (there is no
  implicit `0.0.0.0` bind). **`http://` agent URLs send the bearer token in
  clear text — only use them on trusted networks; prefer `https://`.**
- `ssh-relay` — run `ssh <host> wakeonlan -i <broadcast> <mac>` with strict
  host-key checking (`StrictHostKeyChecking=yes`) against a `knownHosts` file
  from the configuration.

### Readiness

After the wake packet was sent, every configured readiness check must pass:

- `ready.tcp` — TCP probe of a `host:port` target.
- `ready.kubernetesNodeReady` — the Kubernetes Node `Ready` condition (requires
  `kubernetesNode` and in-cluster service-account credentials).

The packet is sent again every 15 seconds until they do. A node that passes them
from the start, for example after a restart of the proxy, gets no packet.

With no `ready` section the node counts as ready as soon as the packet was
sent.

### Triggers (HTTP)

`triggers` entries bind HTTP listeners that wake a configured `node` on demand
and reverse-proxy requests to it. Requests are routed by the `Host` header
(port stripped); `hostname: "*"` (at most one per trigger, wherever it is
listed) takes every host no other entry matches, otherwise an unknown host is a
`404`. `pathRoutes` override the upstream target per path prefix.
The listener serves `GET /wol-proxy/status` (`{"state": "sleeping|waking|ready",
"node": ...}`) on every trigger port.

```yaml
triggers:
  - http:
      listen: "0.0.0.0:8080"   # required, explicit host:port
      node: desktop            # must name a configured node
      wakeMode: wakePage       # blocking (default) | wakePage
      hosts:
        - hostname: app.example
          target: "192.0.2.30:8000"
          pathRoutes:
            - prefix: /api
              target: "192.0.2.30:9000"
        - hostname: "*"          # optional catch-all, matched last
          target: "192.0.2.30:8000"
      cachedPaths: [/api/health]
      cachedPathDefaults:
        /api/health: '{"status": "starting"}'
      wakePage:                # optional; any of lang, title, text, readyTitle,
        title: Starting up     # readyText, wakingText, sleepingText
```

- `wakeMode: blocking` — the request waits until the node is ready (or the
  wake times out), then is proxied.
- `wakeMode: wakePage` — GET requests get a wake-up page (strings
  configurable via `wakePage`, English defaults) that polls
  `/wol-proxy/status` and reloads when the node is ready; other requests get
  `503` with `Retry-After: 5`.
- `cachedPaths` — GET requests to these paths are served from the last
  successful upstream response while the node is not ready, seeded from
  `cachedPathDefaults`. These answers never wake the node and do not count as
  activity; once the node is ready the requests are proxied and do count.
- WebSocket requests are relayed with subprotocol negotiation; hop-by-hop
  headers are stripped in both directions. Request and response bodies are
  streamed without a size limit; WebSocket messages are capped at 100 MiB.
- If the upstream cannot be reached after the node is ready, the proxy
  answers `502 Upstream service unavailable`.

### Triggers (TCP)

`triggers` entries can also bind raw-TCP listeners that wake a configured
`node` on connect and then pipe bytes in both directions (protocol-agnostic;
the intended use is SSH). Every accepted connection:

1. probes the `target`; when it is down the node is woken (concurrent
   connections share one wake) and client bytes are buffered up to
   `maxBufferBytes` — beyond that TCP backpressure applies, no data is
   dropped;
2. waits until the target accepts connections (up to `wakeTimeoutSeconds`),
   then flushes the buffered bytes first — bounded by `flushTimeoutSeconds`
   and watching the client (a reset ends the session; bytes the client sends
   during the flush are kept and forwarded after the early bytes) — and pipes
   both ways with correct half-close (an EOF in one direction keeps the other
   direction open);
3. counts every byte in either direction as node activity. A session silent
   for `idleTimeoutMinutes` releases its power-coordinator claim but stays
   connected — a session still connecting (probing or waking) is exempt; the
   next byte re-acquires the claim before it is forwarded, and the connection
   closes when that fails.

Rejected connections (gate denial, gate unavailability, the session limit or
wake timeout) get `rejectBanner` (or a default message) and a close; the
default message for an unavailable gate hints at a retry.

Every gate call of one listener (acquire, release, reconcile and the retry
queue's workers) is serialised behind a single mutex, so the gate sees one
call at a time and a reconcile can never race a session's claim
bookkeeping. This is a deliberate throughput limit: a slow gate call delays
the calls queued behind it. Every caller therefore bounds its whole
lock+call by an overall budget of two `gateTimeoutSeconds` and treats an
elapsed budget as gate unavailability (the client is told to try again)
rather than stalling indefinitely; the retry-queue workers yield to foreground
sessions (`try_lock` first, back off when the mutex is busy). A gate that is
routinely slower than the budget turns into widespread "try again" verdicts,
so keep gate calls fast.

```yaml
triggers:
  - tcp:
      listen: "0.0.0.0:2222"    # required, explicit host:port, unique
      target: "192.0.2.20:22"   # required, host:port proxied to once up
      node: desktop             # must name a configured node
      probeTimeoutSeconds: 2    # timeout of one probe attempt (default 2)
      wakeTimeoutSeconds: 300   # wait budget before rejection (default 300)
      idleTimeoutMinutes: 30    # claim release after byte silence (default 30)
      maxBufferBytes: 65536     # client bytes buffered while waking (default 65536, at most 1 MiB)
      maxSessions: 256          # live sessions of the listener (default 256)
      flushTimeoutSeconds: 10   # budget for the early-byte flush (default 10)
      gateTimeoutSeconds: 10    # timeout of one gate call (default 10)
      reconcileIntervalSeconds: 60  # gate reconcile interval (default 60)
      # rejectBanner: "..."     # replaces the default rejection message
```

### Shutdown

On `SIGTERM`/`SIGINT` the listeners stop accepting. TCP trigger sessions keep
running for up to `shutdown.drainTimeoutSeconds` (default 30) and are then
ended; their claims and metrics are released exactly once. The admin
endpoints (`/healthz`, `/readyz`, `/metrics`) stay up until the drain ends,
so a scrape or probe during the drain still works; a trigger that somehow
outlives the drain is force-stopped 5 seconds after it.

### Leader election and interlock (stage 4)

Both sections are optional; when they are absent the proxy behaves exactly as
before (the in-memory session gate, no leader election).

`leaderElection` runs a Lease-based election (`wol-proxy-coordinator` by
default): exactly one replica holds the Lease — renewed every
`renewIntervalSeconds` (default 5) with a 15-second `leaseDurationSeconds` —
and runs the sleep coordinator; a non-leader retries the
acquisition every `retryPeriodSeconds` (default 2) and takes over a Lease it
has seen unchanged for the whole lease duration, with a compare-and-swap on
its `resourceVersion` (no clock comparison between nodes). The leader steps
down at the lease deadline even when an API call hangs, so it never acts as
leader once another replica may have taken the Lease. `leaderElection`
requires the `interlock` section.

`interlock` is the durable session gate: every replica writes its own key
`activity.<POD_NAME>` into the shared ConfigMap (`wol-proxy-interlock` by
default) — the active session count per node plus a heartbeat timestamp
refreshed every `heartbeatIntervalSeconds` (default 10). Every write is a
compare-and-swap on the ConfigMap `resourceVersion` with bounded, jittered
retries on conflict. Readers ignore entries older than `entryTtlSeconds`
(default 45, more than twice the heartbeat interval): a replica that died stops
blocking the cluster. The heartbeat keeps running while sessions drain. An unreachable
API fails a gate call with `Unavailable` — the gate never silently succeeds.
The entry also carries the in-flight HTTP requests and the last activity per
node; new activity after a quiet period is written at once, not at the next
heartbeat. An entry that cannot be parsed counts as active until it is removed
by hand.

The same ConfigMap holds the leader's state: `owner`, `node.<name>` (epoch and
phase per node) and `epoch`, the highest node epoch. Unknown keys, labels and
annotations are left alone.

Both sections need the pod environment (`POD_NAME`, `POD_NAMESPACE`), the
in-cluster service account and RBAC for Lease and ConfigMap
`get`/`create`/`update` in the namespace.

### Sleep

A node with a `sleep` section is suspended by the leader when nothing used it
for `idleAfterMinutes` (1 to 1440). It requires `interlock`, `leaderElection`
and the node's `kubernetesNode`.

```yaml
nodes:
  - name: desktop
    kubernetesNode: k8s-desktop
    # mac, wake, ready ...
    sleep:
      idleAfterMinutes: 30
      host: "192.0.2.20"        # SSH destination of the power guard, unique
      user: power-guard
      keyPath: /etc/wol-proxy/guard-key
      knownHosts: /etc/wol-proxy/known_hosts
triggers:
  - pods:                       # pods that need the node awake
      node: desktop             # must have a sleep section
      namespace: builds
      labelSelector: app=build  # optional
      includeFinished: false    # also count Succeeded and Failed pods
```

Every 5 seconds, independently per node:

1. While the Kubernetes node is not Ready, a matching pod or an open session or
   request on any replica wakes it, at most every 15 seconds. So a machine that
   is suspended by hand wakes up again while a session through the proxy counts.
2. When it is Ready, the leader fences its epoch at the host's power guard and
   waits until the kubelet renewed its node Lease. From then on the node is
   *accepting*, and its idle time starts again.
3. When no pod needs it, no replica counts a session or request for it and the
   idle time is over, the leader records `suspending`, checks all of that again
   and sends the suspend. The used epoch is always retired afterwards, so a
   delayed request cannot hit the node once it is back in use.

Any failure or unknown answer (Kubernetes API, SSH) means: no suspend, and a new
fence first. Losing the leadership stops everything at once; the next leader
starts at step 2 with a new epoch. A leader that finds another `owner` in the
ConfigMap, or a recreated ConfigMap, stays passive until a new election: restart
the pod after such a change.

Suspends only ever go through the fenced power guard (see below). The unfenced
`ssh ... systemctl suspend` of the Python version is intentionally not ported.

**Operator recovery.** A node whose phase is `releasing` had a gate release with
an unknown outcome (a lost response, or a leader that died). It is neither woken
nor suspended by the coordinator, and the log names it. While it is the first
node of the admission group, no other node of the group is suspended either. A
`releasing` phase that the Python version left in the key `phase` blocks every
node the same way at the takeover. Check that no release
request is in flight anymore, then set the phase in its `node.<name>` key to
`idle` and keep the epoch, e.g. `{"epoch":12,"phase":"idle"}`. Never lower
`epoch`: the host guards refuse older ones.

A guard that refuses with "suspend is unresolved" after a power loss is cleared
at boot by a host unit, or by hand with `dark-factory-power-guard complete` on
the host.

This needs additional RBAC: `get` on Nodes, `get` on Leases in
`kube-node-lease`, and `list` on Pods in every namespace of a `pods` rule.

### Dark Factory admission

The optional `admission` section serves the webhook of the Dark Factory sandbox
namespace over HTTPS, on every replica and also while sessions drain. It
requires `sleep` on each of its nodes.

```yaml
admission:
  listen: "0.0.0.0:9443"
  namespace: sandboxes
  instance: dark-factory        # label dark-factory.io/instance
  storageClass: shared-nfs      # of the task claims
  deleteActor: system:serviceaccount:dark-factory:control-plane
  nodes: [desktop, gpu]         # names from `nodes`
  certPath: /run/admission/tls.crt
  keyPath: /run/admission/tls.key
triggers:
  - pods: {node: desktop, namespace: sandboxes, includeFinished: true}
  - pods: {node: gpu, namespace: sandboxes, includeFinished: true}
```

- `/mutate` adds a scheduling gate to every new pod. The gated pod wakes the
  nodes through the `pods` triggers, which are required for each node without a
  `labelSelector`.
- Once all nodes accept, the leader sets the first node to `releasing`, reserves
  the task's claim for the pod (`workspace_records` in the interlock ConfigMap)
  and removes the gate. `/validate` allows that only with the token of the
  current release, and a binding only to one of the nodes and with a
  reservation. A lost answer to the removal of a gate is an unknown
  outcome: see *Operator recovery* above. A pod that cannot be released stays
  gated, is named in the log and does not hold up the others.
- `nodes` are names of this configuration; bindings and reservations use their
  `kubernetesNode`. Changing that list or its order blocks the next run of every
  task that already has a reservation.
- `workspace_records` must exist: create the ConfigMap with
  `workspace_records: '{}'`. A missing key keeps every gate closed.
- The certificate is read at start (a problem ends the process) and again every
  5 minutes.
- Power actions on these nodes stop unless both webhook configurations named
  `dark-factory-sandbox-gate` are in place and fail closed.

Additional RBAC: `get`, `list` and `patch` on Pods and `get` on
PersistentVolumeClaims in the namespace, and `get` on
`mutatingwebhookconfigurations` and `validatingwebhookconfigurations`.

The Kubernetes client never retries a request on its own; the next tick,
heartbeat or gate call does.

### Validation

`validate` reports every problem at once: duplicate node names, duplicate MAC
addresses, duplicate listen ports, duplicate TCP trigger targets, unknown
fields, bad addresses, missing references (`wol-agent` without `agent.urls`,
`kubernetesNodeReady` without `kubernetesNode`), non-positive timeouts, a `sleep`
section without its requirements or with a host another node uses, a `pods`
trigger on a node without `sleep`, a trigger that does not set exactly one of
`http`/`tcp`/`pods`, and an `admission` node without `sleep` or its `pods`
trigger. Whether the certificate files exist is checked by `serve` only.

## Admin port

`admin.listen` defaults to `0.0.0.0:9109`. It must stay on the pod IP (not
`127.0.0.1`) so kubelet probes and Prometheus can reach it, but that means
`/metrics` is served **unauthenticated** to anything that can reach the pod.
Restrict access at the network layer: a NetworkPolicy that only allows the
monitoring namespace (or the kubelet node subnet) to the admin port, and never
expose it through an Ingress or `Service` of type `LoadBalancer`.

### Metrics

`/metrics` exposes the Open Metrics registry (prometheus-client appends the
`_total` suffix to counters, so the exported names are):

- `wol_proxy_wake_attempts_total`, `wol_proxy_wake_failures_total`,
  `wol_proxy_wake_success_total` (counters, labels `node`, `method`),
- `wol_proxy_node_phase` (gauge: 0 sleeping, 1 waking, 2 ready),
- `wol_proxy_coordinator_accepting` (gauge, label `node`: 1 while this replica
  leads and the node is up and fenced),
  `wol_proxy_coordinator_suspends_total` (confirmed suspends, label `node`),
- `wol_proxy_tcp_active_sessions` (gauge, label `listen`),
- `wol_proxy_tcp_accepted_total`, `wol_proxy_tcp_rejected_total`,
  `wol_proxy_tcp_wake_timeouts_total`,
  `wol_proxy_tcp_bytes_forwarded_total` (counted only after a successful
  write), `wol_proxy_tcp_idle_releases_total`,
  `wol_proxy_tcp_reacquire_failures_total`,
  `wol_proxy_tcp_release_retries_total` (labels: `listen`),
- `wol_proxy_tcp_release_queue_depth` (gauge: claims waiting for a release
  retry, label `listen`).

## Host power guard

The host-side power guard (`host/power_guard.py`, `host/power_command.sh`) is
a separate Python component installed by
`ansible/roles/dark-factory-power-guard`. Its tests run with:

```bash
python3 -m unittest discover -s host/tests
```