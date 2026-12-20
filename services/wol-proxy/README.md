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

With no `ready` section the node counts as ready as soon as the packet was
sent.

### Triggers (HTTP)

`triggers` entries bind HTTP listeners that wake a configured `node` on demand
and reverse-proxy requests to it. Requests are routed by the `Host` header
(port stripped); `pathRoutes` override the upstream target per path prefix.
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
      cachedPaths: [/api/health]
      cachedPathDefaults:
        /api/health: '{"status": "starting"}'
```

- `wakeMode: blocking` — the request waits until the node is ready (or the
  wake times out), then is proxied.
- `wakeMode: wakePage` — GET requests get a wake-up page (strings
  configurable via `wakePage`, English defaults) that polls
  `/wol-proxy/status` and reloads when the node is ready; other requests get
  `503` with `Retry-After: 5`.
- `cachedPaths` — GET requests to these paths are served from the last
  successful upstream response while the node is asleep, seeded from
  `cachedPathDefaults`.
- WebSocket requests are relayed with subprotocol negotiation; hop-by-hop
  headers are stripped in both directions and request/response bodies are
  capped at 100 MiB.
- If the upstream cannot be reached after the node is ready, the proxy
  answers `502 Upstream service unavailable`.

### Validation

`validate` reports every problem at once: duplicate node names, duplicate MAC
addresses, duplicate listen ports, unknown fields, bad addresses, missing
references (`wol-agent` without `agent.urls`, `kubernetesNodeReady` without
`kubernetesNode`).

## Admin port

`admin.listen` defaults to `0.0.0.0:9109`. It must stay on the pod IP (not
`127.0.0.1`) so kubelet probes and Prometheus can reach it, but that means
`/metrics` is served **unauthenticated** to anything that can reach the pod.
Restrict access at the network layer: a NetworkPolicy that only allows the
monitoring namespace (or the kubelet node subnet) to the admin port, and never
expose it through an Ingress or `Service` of type `LoadBalancer`.

## Host power guard

The host-side power guard (`host/power_guard.py`, `host/power_command.sh`) is
a separate Python component installed by
`ansible/roles/dark-factory-power-guard`. Its tests run with:

```bash
python3 -m unittest discover -s host/tests
```