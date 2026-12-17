from dataclasses import dataclass, field

import yaml


@dataclass
class BackendConfig:
    """Port-based backend (existing, e.g. Ollama)."""
    name: str
    listen_port: int
    target_host: str
    target_port: int
    wol_mac: str
    wol_host: str = ""
    wol_broadcast: str = "192.168.2.255"
    idle_timeout_minutes: int = 30
    wake_timeout_seconds: int = 120
    ssh_user: str = ""
    ssh_key_path: str = "/secrets/ssh-key"
    cached_paths: list[str] = field(default_factory=list)
    cached_path_defaults: dict[str, str] = field(default_factory=dict)


@dataclass
class PathRoute:
    """Route a path prefix to a different target."""
    prefix: str
    target: str

    @property
    def target_host(self) -> str:
        return self.target.rsplit(":", 1)[0]

    @property
    def target_port(self) -> int:
        return int(self.target.rsplit(":", 1)[1])


@dataclass
class NodeGroupBackend:
    """A single app behind a NodeGroup, routed by hostname."""
    hostname: str
    target: str  # e.g. "paperless.paperless.svc.cluster.local:8000"
    path_routes: list[PathRoute] = field(default_factory=list)

    @property
    def target_host(self) -> str:
        return self.target.rsplit(":", 1)[0]

    @property
    def target_port(self) -> int:
        return int(self.target.rsplit(":", 1)[1])

    def resolve_target(self, path: str) -> tuple[str, int]:
        """Return (host, port) for the given request path."""
        for route in self.path_routes:
            if path.startswith(route.prefix):
                return route.target_host, route.target_port
        return self.target_host, self.target_port


@dataclass
class SandboxWorkerConfig:
    node: str
    suspend_host: str
    wol_mac: str
    wol_host: str
    wol_broadcast: str
    power_key_path: str
    known_hosts_path: str
    power_ssh_user: str = "dark-factory-power"


@dataclass
class SandboxPoolConfig:
    workers: list[SandboxWorkerConfig]
    backends: list[str]


@dataclass
class NodeGroupConfig:
    """Host-based backend group sharing one physical node."""
    name: str
    listen_port: int
    wol_mac: str
    wol_host: str = ""
    wol_broadcast: str = "192.168.2.255"
    suspend_host: str = ""
    ssh_user: str = ""
    ssh_key_path: str = "/secrets/ssh-key"
    idle_timeout_minutes: int = 30
    wake_timeout_seconds: int = 120
    health_check_host: str = ""  # Any backend to TCP-check for node liveness
    backends: list[NodeGroupBackend] = field(default_factory=list)
    sandbox_namespace: str = ""
    sandbox_instance: str = ""
    sandbox_workspace_storage_class: str = ""
    sandbox_workspace_delete_actor: str = ""
    kubernetes_node: str = ""
    sandbox_admission_enabled: bool = False
    sandbox_power_interlock_enabled: bool = False
    # Staged only: pod observation alone cannot protect an in-flight start.
    coder_workspace_namespace: str = ""
    coder_preflight_token_path: str = ""
    # Dark Factory image build pods: running ones wake the node and block sleep.
    build_namespace: str = ""
    power_ssh_user: str = "dark-factory-power"
    sandbox_pool: SandboxPoolConfig | None = None


@dataclass
class SshTargetConfig:
    """Raw TCP SSH entry point that wakes a sandbox node on connect."""
    name: str
    listen_port: int
    target_host: str  # Node IP exposing the sandbox SSH hostPort
    target_port: int  # hostPort on that node
    wol_mac: str
    wol_host: str
    wol_broadcast: str = "192.168.2.255"
    wake_timeout_seconds: int = 300
    idle_timeout_minutes: int = 30
    ssh_user: str = ""
    ssh_key_path: str = "/secrets/ssh-key"


@dataclass
class Config:
    backends: list[BackendConfig] = field(default_factory=list)
    node_groups: list[NodeGroupConfig] = field(default_factory=list)
    ssh_targets: list[SshTargetConfig] = field(default_factory=list)


def optional_boolean(config: dict, name: str) -> bool:
    value = config.get(name, False)
    if type(value) is not bool:
        raise ValueError(f"{name} must be a boolean")
    return value


def present(raw: dict, mapping: dict[str, str]) -> dict:
    """Map YAML keys to dataclass fields, omitting absent keys so defaults apply."""
    return {attr: raw[key] for attr, key in mapping.items() if key in raw}


def ssh_port(entry: dict, key: str, target: str) -> int:
    value = entry.get(key)
    if type(value) is not int or not 1 <= value <= 65535:
        raise ValueError(f"SSH target {target} {key} must be a port number")
    return value


def ssh_positive_int(entry: dict, key: str, target: str) -> None:
    if key in entry and (type(entry[key]) is not int or entry[key] <= 0):
        raise ValueError(f"SSH target {target} {key} must be a positive integer")


def load_config(path: str) -> Config:
    with open(path) as f:
        raw = yaml.safe_load(f)

    backend_keys = {
        "wol_host": "wolHost", "wol_broadcast": "wolBroadcast",
        "idle_timeout_minutes": "idleTimeoutMinutes", "wake_timeout_seconds": "wakeTimeoutSeconds",
        "ssh_user": "sshUser", "ssh_key_path": "sshKeyPath",
        "cached_paths": "cachedPaths", "cached_path_defaults": "cachedPathDefaults",
    }
    backends = [
        BackendConfig(
            name=b["name"],
            listen_port=b["listenPort"],
            target_host=b["targetHost"],
            target_port=b["targetPort"],
            wol_mac=b["wolMac"],
            **present(b, backend_keys),
        )
        for b in raw.get("backends", [])
    ]

    node_group_keys = {
        "wol_host": "wolHost", "wol_broadcast": "wolBroadcast", "suspend_host": "suspendHost",
        "ssh_user": "sshUser", "ssh_key_path": "sshKeyPath",
        "idle_timeout_minutes": "idleTimeoutMinutes", "wake_timeout_seconds": "wakeTimeoutSeconds",
        "health_check_host": "healthCheckHost", "sandbox_namespace": "sandboxNamespace",
        "sandbox_instance": "sandboxInstance",
        "sandbox_workspace_storage_class": "sandboxWorkspaceStorageClass",
        "sandbox_workspace_delete_actor": "sandboxWorkspaceDeleteActor",
        "kubernetes_node": "kubernetesNode",
        "coder_workspace_namespace": "coderWorkspaceNamespace",
        "coder_preflight_token_path": "coderPreflightTokenPath",
        "build_namespace": "buildNamespace",
        "power_ssh_user": "powerSshUser",
    }
    node_groups = []
    for ng in raw.get("nodeGroups", []):
        pool = ng.get("sandboxPool")
        if pool is not None:
            if not isinstance(pool, dict) or not isinstance(pool.get("workers"), list) or not isinstance(pool.get("backends"), list):
                raise ValueError("sandboxPool requires worker and backend lists")
            workers = []
            for worker in pool["workers"]:
                if not isinstance(worker, dict):
                    raise ValueError("invalid sandbox worker")
                workers.append(SandboxWorkerConfig(
                    node=worker["node"], suspend_host=worker["suspendHost"], wol_mac=worker["wolMac"],
                    wol_host=worker["wolHost"], wol_broadcast=worker["wolBroadcast"],
                    power_key_path=worker["powerKeyPath"], known_hosts_path=worker["knownHostsPath"],
                    power_ssh_user=worker.get("powerSshUser", "dark-factory-power"),
                ))
            pool = SandboxPoolConfig(workers=workers, backends=pool["backends"])
        ng_backends = []
        for nb in ng.get("backends", []):
            path_routes = [
                PathRoute(prefix=pr["prefix"], target=pr["target"])
                for pr in nb.get("pathRoutes", [])
            ]
            ng_backends.append(
                NodeGroupBackend(
                    hostname=nb["hostname"],
                    target=nb["target"],
                    path_routes=path_routes,
                )
            )
        node_groups.append(
            NodeGroupConfig(
                name=ng["name"],
                listen_port=ng["listenPort"],
                wol_mac=ng["wolMac"],
                backends=ng_backends,
                sandbox_admission_enabled=optional_boolean(ng, "sandboxAdmissionEnabled"),
                sandbox_power_interlock_enabled=optional_boolean(ng, "sandboxPowerInterlockEnabled"),
                sandbox_pool=pool,
                **present(ng, node_group_keys),
            )
        )

    taken_listen_ports = {backend.listen_port for backend in backends}
    taken_listen_ports.update(group.listen_port for group in node_groups)
    ssh_targets = []
    seen_names: set[str] = set()
    seen_macs: set[str] = set()
    seen_hosts: set[str] = set()
    for entry in raw.get("sshTargets", []):
        if not isinstance(entry, dict):
            raise ValueError("SSH targets must be mappings")
        name = entry.get("name", "")
        if not isinstance(name, str) or not name:
            raise ValueError("SSH target requires a name")
        if name in seen_names:
            raise ValueError(f"duplicate SSH target name: {name}")
        seen_names.add(name)
        listen_port = ssh_port(entry, "listenPort", name)
        target_port = ssh_port(entry, "targetPort", name)
        if listen_port in taken_listen_ports:
            raise ValueError(f"SSH target {name} listenPort collides with another listener")
        taken_listen_ports.add(listen_port)
        for key in ("targetHost", "wolMac", "wolHost", "sshUser"):
            value = entry.get(key, "")
            if not isinstance(value, str) or not value:
                raise ValueError(f"SSH target {name} requires {key}")
        if entry["wolMac"].lower() in seen_macs:
            raise ValueError(f"duplicate SSH target MAC: {name}")
        seen_macs.add(entry["wolMac"].lower())
        if entry["targetHost"] in seen_hosts:
            raise ValueError(f"duplicate SSH target host: {name}")
        seen_hosts.add(entry["targetHost"])
        ssh_positive_int(entry, "wakeTimeoutSeconds", name)
        ssh_positive_int(entry, "idleTimeoutMinutes", name)
        ssh_targets.append(SshTargetConfig(
            name=name,
            listen_port=listen_port,
            target_host=entry["targetHost"],
            target_port=target_port,
            wol_mac=entry["wolMac"],
            wol_host=entry["wolHost"],
            ssh_user=entry["sshUser"],
            **present(entry, {
                "wol_broadcast": "wolBroadcast", "wake_timeout_seconds": "wakeTimeoutSeconds",
                "idle_timeout_minutes": "idleTimeoutMinutes", "ssh_key_path": "sshKeyPath",
            }),
        ))

    return Config(backends=backends, node_groups=node_groups, ssh_targets=ssh_targets)
