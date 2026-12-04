"""Reconcile Pangolin public resources with routes.json.

Ownership marker: Pangolin's public-resource API has no tag/label/metadata field
we can rely on, so a resource is *managed by this reconciler* if and only if its
name starts with MANAGED_PREFIX ("Kubernetes "). Every route in routes.json must
use that prefix (validated at startup). Resources without the prefix are never
modified or deleted. Pruning deletes managed resources whose hostname is no
longer declared in routes.json.

A resource is only prunable if, in addition to the prefix, it is an HTTP resource with a
non-empty fullDomain under one of the organization's Pangolin domains. Anything else is
logged and skipped. The reconciler owns all targets of managed resources: targets on other
sites or not matching routes.json are removed. Hostnames are compared lowercase.

Safety guards for pruning (pruning is skipped, and the job fails, when tripped):
  * routes.json has zero routes;
  * more than PRUNE_MAX_DELETES (default 3) resources would be deleted;
  * more than PRUNE_MAX_SHARE (default 0.5) of the prunable managed resources would be deleted.

Dry-run (--dry-run or PANGOLIN_DRY_RUN=1) logs intended mutations and performs
none. Read-only GETs are still made.

Target updates: a target on the configured site is updated in place (POST /target/{id}),
so there is no gap. If the resource has no target on that site, a new one is created. All
other targets are removed afterwards.

Stdlib only; writes nothing to disk (read-only root FS, UID 65532).
"""
import json
import os
import ssl
import sys
from pathlib import Path
from urllib.request import Request, urlopen

MANAGED_PREFIX = "Kubernetes "
DEFAULT_MAX_DELETES = 3
DEFAULT_MAX_SHARE = 0.5
CONFIG_PATH = os.environ.get("ROUTES_CONFIG", "/config/routes.json")


def items(value):
    if isinstance(value, list):
        return value
    if isinstance(value, dict):
        return next((item for item in value.values() if isinstance(item, list)), [])
    return []


def request(url, method="GET", data=None, headers=None, context=None, wrapped=True):
    body = json.dumps(data).encode() if data is not None else None
    request_headers = {"Content-Type": "application/json", **(headers or {})}
    with urlopen(Request(url, data=body, method=method, headers=request_headers), timeout=20, context=context) as response:
        result = json.load(response)
        return result.get("data") if wrapped else result


def service_ip(service):
    token = Path("/var/run/secrets/kubernetes.io/serviceaccount/token").read_text()
    ca = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt"
    url = f"https://kubernetes.default.svc/api/v1/namespaces/{service['namespace']}/services/{service['name']}"
    result = request(
        url,
        headers={"Authorization": f"Bearer {token}"},
        context=ssl.create_default_context(cafile=ca),
        wrapped=False,
    )
    ports = result["spec"].get("ports", [])
    if not any(port["port"] == service["port"] for port in ports):
        raise RuntimeError(f"{service['namespace']}/{service['name']} has no port {service['port']}")
    return result["spec"]["clusterIP"]


def api(config, method, path, data=None):
    return request(
        f"{config['api']}{path}",
        method,
        data,
        {"Authorization": f"Bearer {os.environ['PANGOLIN_API_KEY']}"},
    )


def hostname_of(route):
    host = route["domain"] if route["subdomain"] is None else f"{route['subdomain']}.{route['domain']}"
    return host.lower()


def resource_host(resource):
    return (resource.get("fullDomain") or "").lower()


def is_managed(resource):
    return str(resource.get("name", "")).startswith(MANAGED_PREFIX)


def under_domain(host, base):
    base = base.lower()
    return host == base or host.endswith("." + base)


def validate(config):
    for route in config["routes"]:
        if not route["name"].startswith(MANAGED_PREFIX):
            raise RuntimeError(f"route {route['name']!r} must start with {MANAGED_PREFIX!r} (ownership marker)")
    for route in config["routes"]:
        for key in ("domain", "subdomain"):
            if route[key] is not None and route[key] != route[key].lower():
                raise RuntimeError(f"route {route['name']!r}: {key} must be lowercase")
    hosts = [hostname_of(route) for route in config["routes"]]
    if len(hosts) != len(set(hosts)):
        raise RuntimeError("duplicate hostnames in routes.json")


class Reconciler:
    def __init__(self, config, dry_run=False, max_deletes=DEFAULT_MAX_DELETES, max_share=DEFAULT_MAX_SHARE,
                 api_fn=None, service_ip_fn=None):
        self.config = config
        self.dry_run = dry_run
        self.max_deletes = max_deletes
        self.max_share = max_share
        self._api = api_fn or (lambda method, path, data=None: api(config, method, path, data))
        self._service_ip = service_ip_fn or service_ip
        self.org = config["organization"]
        self.created_ids = set()

    def read(self, path):
        return self._api("GET", path)

    def write(self, method, path, data=None):
        """Every mutating call goes through here so dry-run can't leak one."""
        if self.dry_run:
            print(f"[dry-run] {method} {path} {json.dumps(data) if data is not None else ''}".rstrip())
            return None
        return self._api(method, path, data)

    def reconcile_route(self, route, domains, resources):
        domain = next((item for item in domains if item["baseDomain"].lower() == route["domain"]), None)
        if not domain:
            raise RuntimeError(f"Pangolin domain not found: {route['domain']}")

        hostname = hostname_of(route)
        resource = next((item for item in resources if resource_host(item) == hostname), None)
        if resource and resource.get("name") != route["name"]:
            raise RuntimeError(f"refusing to adopt {hostname}: name does not match")
        if not resource:
            print(f"create resource {route['name']} ({hostname})")
            resource = self.write("PUT", f"/org/{self.org}/public-resource", {
                "name": route["name"],
                "http": True,
                "subdomain": route["subdomain"],
                "domainId": domain["domainId"],
                "protocol": "tcp",
            })
            if resource is None:  # dry-run: nothing exists yet to attach policy/targets to
                return
            self.created_ids.add(resource["resourceId"])
        rid = resource["resourceId"]

        if route.get("public"):
            self.write("PUT", f"/public-resource-policy/{rid}/access-control", {
                "sso": False,
                "userIds": [],
                "roleIds": [],
            })

        ip = self._service_ip(route["service"])
        port = route["service"]["port"]
        site = self.config["siteId"]
        health = self.config["healthCheck"]
        targets = items(self.read(f"/public-resource/{rid}/targets"))
        wanted = lambda t: t.get("siteId") == site and t.get("ip") == ip and t.get("port") == port and t.get("method") == "http"
        keep = next((t for t in targets if wanted(t)), None)
        spec = {"siteId": site, "ip": ip, "port": port, "method": "http"}
        same_site = next((t for t in targets if t.get("siteId") == site), None)
        if keep:
            target_id = keep["targetId"]
        elif same_site:
            # Update a target of our own site in place via POST /target/{id}: no gap
            # in routing, unlike delete-all-then-create.
            keep = same_site
            target_id = keep["targetId"]
            print(f"update target {target_id} of {hostname} in place -> {ip}:{port}")
        else:
            print(f"create target of {hostname} -> {ip}:{port}")
            created = self.write("PUT", f"/public-resource/{rid}/target", spec)
            if created is None:
                return
            target_id = created["targetId"]
        self.write("POST", f"/target/{target_id}", {
            **spec,
            "enabled": True,
            "hcEnabled": True,
            "hcHostname": ip,
            "hcMode": health["mode"],
            "hcPort": port,
            "hcInterval": health["interval"],
            "hcUnhealthyInterval": health["unhealthyInterval"],
            "hcTimeout": health["timeout"],
            "hcHealthyThreshold": health["healthyThreshold"],
            "hcUnhealthyThreshold": health["unhealthyThreshold"],
        })
        # Surplus targets (incl. other sites': we own all targets of managed resources)
        # are removed only after the kept one is correct.
        for extra in targets:
            if extra["targetId"] != target_id:
                self.write("DELETE", f"/target/{extra['targetId']}")
        print(f"{hostname} -> {ip}:{port}")

    def prune(self, snapshot, domains):
        """Delete managed resources absent from routes.json. Returns False if blocked by a guard.

        Candidates come from `snapshot`, the resource list fetched before this run created
        anything; resources created in this run are never pruned.
        """
        routes = self.config["routes"]
        if not routes:
            print("prune blocked: routes.json has zero routes", file=sys.stderr)
            return False
        desired = {hostname_of(route) for route in routes}
        bases = [d["baseDomain"] for d in domains]
        managed = []
        for r in snapshot:
            if not is_managed(r):
                continue
            host = resource_host(r)
            if r.get("http") is False or not host or not any(under_domain(host, b) for b in bases):
                print(f"skip {r.get('name')!r}: managed name but not an HTTP resource under a known domain",
                      file=sys.stderr)
                continue
            managed.append(r)
        stale = [r for r in managed
                 if resource_host(r) not in desired and r["resourceId"] not in self.created_ids]
        if not stale:
            return True
        share = len(stale) / len(managed)
        if len(stale) > self.max_deletes or share > self.max_share:
            names = ", ".join(r["name"] for r in stale)
            print(f"prune blocked: would delete {len(stale)}/{len(managed)} managed resources "
                  f"(limits: {self.max_deletes}, {self.max_share:.0%}): {names}", file=sys.stderr)
            return False
        ok = True
        for resource in stale:
            print(f"delete resource {resource['name']} ({resource_host(resource)})")
            try:
                self.write("DELETE", f"/public-resource/{resource['resourceId']}")
            except Exception as error:  # keep deleting the rest; the job still fails
                print(f"delete of {resource['name']} failed: {error}", file=sys.stderr)
                ok = False
        return ok

    def run(self):
        domains = items(self.read(f"/org/{self.org}/domains"))
        resources = items(self.read(f"/org/{self.org}/public-resources"))
        snapshot = list(resources)
        ok = True
        for route in self.config["routes"]:
            try:
                self.reconcile_route(route, domains, resources)
            except Exception as error:  # keep going: one bad route must not block the rest or pruning
                print(f"route {route['name']} failed: {error}", file=sys.stderr)
                ok = False
        return self.prune(snapshot, domains) and ok


def parse_limits(env):
    """Fail closed on invalid limits (RuntimeError) rather than disabling the guard."""
    try:
        max_deletes = int(env.get("PRUNE_MAX_DELETES", DEFAULT_MAX_DELETES))
        max_share = float(env.get("PRUNE_MAX_SHARE", DEFAULT_MAX_SHARE))
    except ValueError as error:
        raise RuntimeError(f"invalid PRUNE_MAX_* value: {error}") from error
    if max_deletes < 0 or not 0 <= max_share <= 1:  # also rejects NaN
        raise RuntimeError("PRUNE_MAX_DELETES must be >= 0 and PRUNE_MAX_SHARE within 0..1")
    return max_deletes, max_share


def main(argv):
    config = json.loads(Path(CONFIG_PATH).read_text())
    if "--self-check" in argv:
        assert items({"routes": [1]}) == [1]
        assert config["routes"][0]["domain"] == "timosur.com"
        validate(config)
        return 0
    validate(config)
    dry_run = "--dry-run" in argv or os.environ.get("PANGOLIN_DRY_RUN", "").lower() in ("1", "true", "yes")
    max_deletes, max_share = parse_limits(os.environ)
    reconciler = Reconciler(config, dry_run=dry_run, max_deletes=max_deletes, max_share=max_share)
    return 0 if reconciler.run() else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
