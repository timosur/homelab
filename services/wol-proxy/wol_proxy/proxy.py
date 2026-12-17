import asyncio
import logging
import subprocess
import time

from aiohttp import (
    ClientError,
    ClientSession,
    ClientTimeout,
    ClientWSTimeout,
    WSMsgType,
    web,
)
from multidict import CIMultiDict

from .config import BackendConfig, NodeGroupBackend, NodeGroupConfig
from .coordinator import SleepCoordinator
from .interlock import Interlock, InterlockError
from .power_client import PowerClient, PowerClientError
from .pool import PoolMonitor, PoolPowerClient, wake_all
from .sandboxes import SandboxMonitor
from .wol import send_wol_packet
from .workspace import WorkspaceVerifier

log = logging.getLogger("wol-proxy")

HOP_BY_HOP_HEADERS = frozenset(
    {
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    }
)


def proxy_headers(
    headers: CIMultiDict[str],
    *,
    strip_content_encoding: bool = False,
    strip_content_length: bool = False,
) -> CIMultiDict[str]:
    """Drop connection-scoped headers before forwarding across a new connection."""
    connection_headers = {
        token.strip().lower()
        for value in headers.getall("Connection", [])
        for token in value.split(",")
    }
    excluded = set(HOP_BY_HOP_HEADERS | connection_headers | {"host"})
    if strip_content_encoding:
        excluded.add("content-encoding")
    if strip_content_length:
        excluded.add("content-length")
    return CIMultiDict(
        (key, value) for key, value in headers.items() if key.lower() not in excluded
    )


def is_websocket_request(request: web.Request) -> bool:
    return request.headers.get("Upgrade", "").lower() == "websocket"


async def relay_websocket(source, destination, touch) -> None:
    async for message in source:
        touch()
        if message.type is WSMsgType.TEXT:
            await destination.send_str(message.data)
        elif message.type is WSMsgType.BINARY:
            await destination.send_bytes(message.data)
        elif message.type in (WSMsgType.CLOSE, WSMsgType.CLOSED, WSMsgType.ERROR):
            break


async def proxy_websocket(
    request: web.Request, target: str, timeout: ClientTimeout, touch
) -> web.WebSocketResponse:
    protocols = request.headers.getall("Sec-WebSocket-Protocol", [])
    requested_protocols = [
        protocol.strip() for value in protocols for protocol in value.split(",")
    ]
    headers = proxy_headers(request.headers)
    for header in (
        "Sec-WebSocket-Extensions",
        "Sec-WebSocket-Key",
        "Sec-WebSocket-Protocol",
        "Sec-WebSocket-Version",
    ):
        headers.popall(header, None)
    async with ClientSession(timeout=timeout) as session, session.ws_connect(
        target,
        headers=headers,
        protocols=requested_protocols,
        timeout=ClientWSTimeout(ws_receive=None),
        compress=0,
        max_msg_size=100 * 1024 * 1024,
    ) as upstream:
        downstream = web.WebSocketResponse(
            protocols=[upstream.protocol] if upstream.protocol else (),
            compress=False,
            max_msg_size=100 * 1024 * 1024,
        )
        await downstream.prepare(request)
        relays = (
            asyncio.create_task(relay_websocket(downstream, upstream, touch)),
            asyncio.create_task(relay_websocket(upstream, downstream, touch)),
        )
        done, pending = await asyncio.wait(relays, return_when=asyncio.FIRST_COMPLETED)
        for relay in pending:
            relay.cancel()
        await asyncio.gather(*done, *pending, return_exceptions=True)
        await downstream.close()
        return downstream


class ProxyBackend:
    def __init__(self, cfg: BackendConfig, *, coordinator: SleepCoordinator | None = None, sleep_managed: bool = False) -> None:
        self.cfg = cfg
        self._coordinator = coordinator
        self._sleep_managed = sleep_managed or coordinator is not None
        self._last_activity = time.monotonic()
        self._is_awake = False
        self._wake_lock = asyncio.Lock()
        self._active_requests = 0
        self._cache: dict[str, str] = dict(cfg.cached_path_defaults)
        self._cached_paths: set[str] = set(cfg.cached_paths)

    # -- Health check -------------------------------------------------------

    async def check_health(self) -> bool:
        try:
            _, writer = await asyncio.wait_for(
                asyncio.open_connection(self.cfg.target_host, self.cfg.target_port),
                timeout=2,
            )
            writer.close()
            await writer.wait_closed()
            return True
        except (OSError, TimeoutError):
            return False

    # -- Wake and wait ------------------------------------------------------

    async def wake_and_wait(self) -> None:
        async with self._wake_lock:
            if await self.check_health():
                self.mark_awake()
                return

            await send_wol_packet(
                self.cfg.wol_mac,
                self.cfg.name,
                self.cfg.wol_host,
                self.cfg.ssh_user,
                self.cfg.ssh_key_path,
                self.cfg.wol_broadcast,
            )
            deadline = time.monotonic() + self.cfg.wake_timeout_seconds
            log.info(
                "[%s] Waiting for backend to wake (timeout: %ds)",
                self.cfg.name,
                self.cfg.wake_timeout_seconds,
            )

            while time.monotonic() < deadline:
                await asyncio.sleep(2)
                if await self.check_health():
                    log.info("[%s] Backend is now awake", self.cfg.name)
                    self.mark_awake()
                    await asyncio.sleep(2)  # let it fully initialise
                    return

            raise RuntimeError(
                f"Backend did not wake within {self.cfg.wake_timeout_seconds}s"
            )

    def mark_awake(self) -> None:
        if not self._is_awake:
            log.info("[%s] Backend detected as awake", self.cfg.name)
            self._is_awake = True

    # -- Suspend ------------------------------------------------------------

    async def suspend(self) -> None:
        if self._sleep_managed:
            raise RuntimeError("coordinated backends cannot suspend outside the power guard")
        if not self.cfg.ssh_user:
            log.info("[%s] No SSH user configured, skipping suspend", self.cfg.name)
            return

        log.info("[%s] Suspending backend via SSH", self.cfg.name)
        proc = await asyncio.create_subprocess_exec(
            "ssh",
            "-i",
            self.cfg.ssh_key_path,
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "ConnectTimeout=10",
            f"{self.cfg.ssh_user}@{self.cfg.target_host}",
            "sudo",
            "systemctl",
            "suspend",
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        output, _ = await proc.communicate()
        # SSH connection drop is expected when the machine suspends
        if proc.returncode in (0, 255):
            log.info("[%s] Backend suspended", self.cfg.name)
            self._is_awake = False
        else:
            log.error(
                "[%s] Suspend failed (rc=%s): %s",
                self.cfg.name,
                proc.returncode,
                output.decode(errors="replace"),
            )

    # -- Activity tracking --------------------------------------------------

    def touch(self) -> None:
        self._last_activity = time.monotonic()

    @property
    def idle_seconds(self) -> float:
        return time.monotonic() - self._last_activity

    # -- Initial state check --------------------------------------------------

    async def check_initial_state(self) -> None:
        if await self.check_health():
            log.info("[%s] Backend already awake on startup", self.cfg.name)
            self.mark_awake()
            self.touch()
        else:
            log.info("[%s] Backend not reachable on startup", self.cfg.name)

    # -- Idle watcher -------------------------------------------------------

    async def idle_watcher(self) -> None:
        if self._sleep_managed:
            log.info("[%s] Idle sleep managed by power coordinator", self.cfg.name)
            return
        if self.cfg.idle_timeout_minutes <= 0:
            log.info("[%s] Idle timeout disabled", self.cfg.name)
            return

        timeout = self.cfg.idle_timeout_minutes * 60
        while True:
            await asyncio.sleep(60)
            if not await self.check_health():
                self._is_awake = False
                continue
            self.mark_awake()
            if self._active_requests:
                continue

            log.info(
                "[%s] Idle for %.0fm / %.0fm",
                self.cfg.name,
                self.idle_seconds / 60,
                self.cfg.idle_timeout_minutes,
            )
            if self.idle_seconds >= timeout:
                log.info(
                    "[%s] Backend idle for %.0fm, suspending",
                    self.cfg.name,
                    self.idle_seconds / 60,
                )
                await self.suspend()

    # -- HTTP reverse proxy -------------------------------------------------

    async def handle_request(self, request: web.Request) -> web.StreamResponse:
        if self._coordinator is None:
            return await self._handle_request(request)

        coordinator = self._coordinator
        proxy = coordinator.proxy
        async with proxy._activity_lock:
            if not coordinator.accepting:
                if request.method == "GET" and request.path in self._cached_paths and request.path in self._cache:
                    return web.Response(text=self._cache[request.path], content_type="application/json")
                proxy._wake_requested = True
                proxy.touch()
                return web.Response(status=503, text="Backend is starting; retry shortly", headers={"Retry-After": "5"})
            if proxy._proxied_requests == 0:
                try:
                    await coordinator.interlock.http_change(1)
                except (ClientError, OSError, TimeoutError, ValueError, InterlockError):
                    coordinator.accepting = False
                    proxy._wake_requested = True
                    proxy.touch()
                    return web.Response(status=503, text="Backend activity cannot be verified")
            proxy._proxied_requests += 1
            proxy._active_requests += 1
        try:
            return await self._handle_request(request)
        finally:
            async with proxy._activity_lock:
                proxy._active_requests -= 1
                proxy._proxied_requests -= 1
                proxy.touch()
                if proxy._proxied_requests == 0:
                    try:
                        await coordinator.interlock.http_change(-1)
                    except (ClientError, OSError, TimeoutError, ValueError, InterlockError) as exc:
                        coordinator.accepting = False
                        log.error("[%s] Cannot clear durable HTTP activity: %s", self.cfg.name, exc)

    async def _handle_request(self, request: web.Request) -> web.StreamResponse:
        path = request.path
        is_cacheable = path in self._cached_paths and request.method == "GET"

        if not await self.check_health():
            # Serve cached response for lightweight polling endpoints
            if is_cacheable and path in self._cache:
                log.info(
                    "[%s] Serving cached %s (backend asleep)", self.cfg.name, path
                )
                return web.Response(
                    text=self._cache[path],
                    content_type="application/json",
                )

            # Non-cacheable request: wake the backend
            self.touch()
            log.info(
                "[%s] Backend not responding, attempting wake for %s %s",
                self.cfg.name,
                request.method,
                path,
            )
            try:
                await self.wake_and_wait()
            except (OSError, RuntimeError, TimeoutError) as exc:
                return web.Response(status=503, text=f"Failed to wake GPU node: {exc}")
        else:
            self.mark_awake()
            self.touch()

        target = (
            f"http://{self.cfg.target_host}:{self.cfg.target_port}{request.path_qs}"
        )

        timeout = ClientTimeout(total=None, sock_connect=10, sock_read=None)
        self._active_requests += 1
        async with ClientSession(timeout=timeout) as session:
            try:
                if is_websocket_request(request):
                    return await proxy_websocket(request, target, timeout, self.touch)
                async with session.request(
                    method=request.method,
                    url=target,
                    headers=proxy_headers(request.headers),
                    data=request.content,
                    allow_redirects=False,
                ) as upstream:
                    # For cacheable endpoints, read full body and cache it
                    if is_cacheable and upstream.status == 200:
                        body = await upstream.read()
                        self._cache[path] = body.decode(errors="replace")
                        return web.Response(
                            status=upstream.status,
                            body=body,
                            content_type="application/json",
                        )

                    resp = web.StreamResponse(
                        status=upstream.status,
                        headers=proxy_headers(
                            upstream.headers,
                            strip_content_encoding=True,
                            strip_content_length=True,
                        ),
                    )

                    content_length = upstream.headers.get("content-length")
                    if content_length:
                        resp.content_length = int(content_length)

                    try:
                        await resp.prepare(request)
                        async for chunk in upstream.content.iter_any():
                            self.touch()
                            await resp.write(chunk)
                        await resp.write_eof()
                    except (ConnectionResetError, ConnectionError):
                        log.info("[%s] Client disconnected during streaming", self.cfg.name)
                    except (ClientError, TimeoutError) as exc:
                        log.warning(
                            "[%s] Upstream disconnected during streaming: %s",
                            self.cfg.name,
                            exc,
                        )
                    return resp
            except (ClientError, TimeoutError) as exc:
                log.warning("[%s] Upstream request failed: %s", self.cfg.name, exc)
                return web.Response(status=502, text="Upstream service unavailable")
            finally:
                self._active_requests -= 1
                self.touch()


class NodeGroupProxy:
    """Host-based HTTP proxy for a group of apps sharing one physical node."""

    def __init__(self, cfg: NodeGroupConfig) -> None:
        self.cfg = cfg
        self._last_activity = time.monotonic()
        self._state = "sleeping"  # sleeping | waking | ready
        self._wake_lock = asyncio.Lock()
        self._active_requests = 0
        self._activity_lock = asyncio.Lock()
        self._proxied_requests = 0
        self._wake_requested = False
        sandbox_configured = any((cfg.sandbox_namespace, cfg.sandbox_instance, cfg.kubernetes_node))
        if not isinstance(cfg.coder_workspace_namespace, str):
            raise ValueError("Coder workspace namespace must be a string")
        if not isinstance(cfg.coder_preflight_token_path, str) or bool(cfg.coder_workspace_namespace) != bool(cfg.coder_preflight_token_path):
            raise ValueError("Coder workspace admission and preflight must be configured together")
        if cfg.coder_workspace_namespace and not cfg.sandbox_power_interlock_enabled:
            raise ValueError("Coder workspace monitoring requires the power interlock")
        if cfg.sandbox_admission_enabled and not sandbox_configured:
            raise ValueError("sandbox admission requires sandbox monitoring")
        if cfg.sandbox_pool is not None:
            workers = cfg.sandbox_pool.workers
            required = ("node", "suspend_host", "wol_mac", "wol_host", "wol_broadcast", "power_key_path", "known_hosts_path", "power_ssh_user")
            if (
                not sandbox_configured or len(workers) < 2 or not cfg.ssh_user or not cfg.ssh_key_path
                or any(not isinstance(getattr(worker, key), str) or not getattr(worker, key) for worker in workers for key in required)
                or workers[0].node != cfg.kubernetes_node
                or workers[0].suspend_host != cfg.suspend_host or workers[0].wol_mac.lower() != cfg.wol_mac.lower()
                or len({worker.suspend_host for worker in workers}) != len(workers)
                or len({worker.wol_mac.lower() for worker in workers}) != len(workers)
            ):
                raise ValueError("sandbox pool requires distinct, fully configured workers and a primary node")
            self._sandbox_monitor = PoolMonitor([
                SandboxMonitor(cfg.sandbox_namespace, cfg.sandbox_instance, worker.node, cfg.coder_workspace_namespace, cfg.build_namespace) for worker in workers
            ])
        else:
            self._sandbox_monitor = (
                SandboxMonitor(cfg.sandbox_namespace, cfg.sandbox_instance, cfg.kubernetes_node, cfg.coder_workspace_namespace, cfg.build_namespace)
                if sandbox_configured else None
            )
        if cfg.sandbox_workspace_storage_class and self._sandbox_monitor is not None:
            primary = (self._sandbox_monitor.monitors[0] if cfg.sandbox_pool is not None
                       else self._sandbox_monitor)
            nodes = (tuple(worker.node for worker in cfg.sandbox_pool.workers)
                     if cfg.sandbox_pool is not None else (cfg.kubernetes_node,))
            verifier = WorkspaceVerifier(primary, cfg.sandbox_namespace, cfg.sandbox_instance,
                                         cfg.sandbox_workspace_storage_class, nodes)
            primary.workspace_check = verifier.check
            primary.workspace_reserve = verifier.reserve
        self._last_sandbox_wake = float("-inf")
        if cfg.sandbox_power_interlock_enabled and not cfg.sandbox_admission_enabled:
            raise ValueError("power interlock requires sandbox admission")
        self._coordinator = None
        if cfg.sandbox_power_interlock_enabled:
            power = (
                PoolPowerClient([
                    PowerClient(worker.suspend_host, worker.power_ssh_user, worker.power_key_path, worker.known_hosts_path)
                    for worker in cfg.sandbox_pool.workers
                ]) if cfg.sandbox_pool is not None else
                PowerClient(cfg.suspend_host, cfg.power_ssh_user, "/run/desktop-power-ssh/id", "/run/desktop-ssh/known_hosts")
            )
            self._coordinator = SleepCoordinator(
                self, self._sandbox_monitor, Interlock(self._sandbox_monitor.monitors[0] if cfg.sandbox_pool is not None else self._sandbox_monitor),
                power,
                self._send_desktop_wake,
                worker_keys=tuple(worker.wol_mac.lower() for worker in cfg.sandbox_pool.workers)
                if cfg.sandbox_pool is not None else (cfg.wol_mac.lower(),),
            )
        self._host_map: dict[str, NodeGroupBackend] = {
            b.hostname: b for b in cfg.backends
        }
        # Use first backend or explicit health_check_host for node liveness
        if cfg.health_check_host:
            h, p = cfg.health_check_host.rsplit(":", 1)
            self._health_host = h
            self._health_port = int(p)
        elif cfg.backends:
            self._health_host = cfg.backends[0].target_host
            self._health_port = cfg.backends[0].target_port
        else:
            self._health_host = ""
            self._health_port = 0

    async def check_node_health(self) -> bool:
        """Check Kubernetes readiness when configured, otherwise probe a backend."""
        if self._sandbox_monitor is not None:
            return await self._sandbox_monitor.node_ready()
        if not self._health_host:
            return False
        try:
            _, writer = await asyncio.wait_for(
                asyncio.open_connection(self._health_host, self._health_port),
                timeout=2,
            )
            writer.close()
            await writer.wait_closed()
            return True
        except (OSError, TimeoutError):
            return False

    async def check_backend_health(self, host: str, port: int) -> bool:
        try:
            _, writer = await asyncio.wait_for(
                asyncio.open_connection(host, port),
                timeout=2,
            )
            writer.close()
            await writer.wait_closed()
            return True
        except (OSError, TimeoutError):
            return False

    async def wake_and_wait(self) -> None:
        async with self._wake_lock:
            if self._state == "ready":
                return
            self._state = "waking"
            try:
                await self._send_desktop_wake()
                deadline = time.monotonic() + self.cfg.wake_timeout_seconds
                while time.monotonic() < deadline:
                    await asyncio.sleep(3)
                    if await self.check_node_health():
                        self._state = "ready"
                        self.touch()
                        log.info("[%s] Node is now awake", self.cfg.name)
                        return
                log.error(
                    "[%s] Node did not wake within %ds",
                    self.cfg.name,
                    self.cfg.wake_timeout_seconds,
                )
            except (ClientError, OSError, RuntimeError, TimeoutError, ValueError, KeyError) as exc:
                log.error("[%s] Failed to wake node: %s", self.cfg.name, exc)
            self._state = "sleeping"

    async def _send_desktop_wake(self) -> None:
        if self.cfg.sandbox_pool is not None:
            async def wake(worker):
                await send_wol_packet(
                    worker.wol_mac, worker.node, worker.wol_host,
                    self.cfg.ssh_user, self.cfg.ssh_key_path, worker.wol_broadcast,
                )
            await wake_all([lambda worker=worker: wake(worker) for worker in self.cfg.sandbox_pool.workers])
            return
        await send_wol_packet(
            self.cfg.wol_mac, self.cfg.name, self.cfg.wol_host,
            self.cfg.ssh_user, self.cfg.ssh_key_path, self.cfg.wol_broadcast,
        )

    async def suspend(self) -> None:
        if self.cfg.sandbox_pool is not None:
            raise RuntimeError("sandbox pool cannot suspend outside the power guard")
        if not self.cfg.ssh_user or not self.cfg.suspend_host:
            return
        log.info(
            "[%s] Suspending node via SSH to %s",
            self.cfg.name,
            self.cfg.suspend_host,
        )
        proc = await asyncio.create_subprocess_exec(
            "ssh",
            "-i",
            self.cfg.ssh_key_path,
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "ConnectTimeout=10",
            f"{self.cfg.ssh_user}@{self.cfg.suspend_host}",
            "sudo",
            "systemctl",
            "suspend",
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        output, _ = await proc.communicate()
        if proc.returncode in (0, 255):
            log.info("[%s] Node suspended", self.cfg.name)
            self._state = "sleeping"
        else:
            log.error(
                "[%s] Suspend failed (rc=%s): %s",
                self.cfg.name,
                proc.returncode,
                output.decode(errors="replace"),
            )

    def touch(self) -> None:
        self._last_activity = time.monotonic()

    @property
    def idle_seconds(self) -> float:
        return time.monotonic() - self._last_activity

    async def check_initial_state(self) -> None:
        try:
            if await self.check_node_health():
                log.info("[%s] Node already awake on startup", self.cfg.name)
                self._state = "ready"
                self.touch()
            else:
                log.info("[%s] Node not reachable on startup", self.cfg.name)
        except (ClientError, OSError, TimeoutError, ValueError, KeyError) as exc:
            log.warning("[%s] Cannot determine initial node state: %s", self.cfg.name, exc)

    async def idle_watcher(self) -> None:
        timeout = self.cfg.idle_timeout_minutes * 60
        while True:
            await asyncio.sleep(60)
            if self._sandbox_monitor is not None:
                # Sandbox creation and node suspension are not atomic. Until a scheduling
                # gate is in place, keep the desktop awake rather than risk suspending a run.
                continue
            if not await self.check_node_health():
                log.info("[%s] Node went offline externally", self.cfg.name)
                self._state = "sleeping"
                continue
            self._state = "ready"
            if self._active_requests:
                continue
            log.info(
                "[%s] Idle %.0fm / %.0fm",
                self.cfg.name,
                self.idle_seconds / 60,
                self.cfg.idle_timeout_minutes,
            )
            if self.idle_seconds >= timeout:
                log.info("[%s] Idle timeout reached, suspending", self.cfg.name)
                await self.suspend()

    async def sandbox_watcher(self) -> None:
        """Wake the desktop when a factory sandbox exists, including unscheduled ones."""
        if self._sandbox_monitor is None:
            return
        while True:
            try:
                if self._coordinator is not None:
                    await self._coordinator.tick()
                    await asyncio.sleep(5)
                    continue
                active = await self._sandbox_monitor.active()
                if active:
                    self.touch()
                    ready = await self._sandbox_monitor.node_ready()
                    now = time.monotonic()
                    if (
                        not ready
                        and self._state != "waking"
                        and now - self._last_sandbox_wake >= self.cfg.wake_timeout_seconds
                    ):
                        self._state = "sleeping"
                        self._last_sandbox_wake = now
                        await self.wake_and_wait()
            except (ClientError, OSError, RuntimeError, TimeoutError, ValueError, KeyError, InterlockError, PowerClientError) as exc:
                log.warning("[%s] Cannot verify sandbox or node state: %s", self.cfg.name, exc)
            await asyncio.sleep(5)

    async def handle_request(self, request: web.Request) -> web.StreamResponse:
        if self._coordinator is None or request.path == "/wol-proxy/status":
            return await self._handle_request(request)
        host = request.host.split(":")[0]
        backend = self._host_map.get(host)
        if backend is None:
            return web.Response(status=404, text=f"Unknown host: {host}")
        async with self._activity_lock:
            if not self._coordinator.accepting:
                self._wake_requested = True
                self.touch()
                if request.method == "GET" and not is_websocket_request(request):
                    from .wake_page import render_wake_page
                    return web.Response(text=render_wake_page(backend.hostname), content_type="text/html")
                return web.Response(status=503, text="Desktop is starting; retry shortly", headers={"Retry-After": "5"})
            if self._proxied_requests == 0:
                try:
                    await self._coordinator.interlock.http_change(1)
                except (ClientError, OSError, TimeoutError, ValueError, InterlockError):
                    self._coordinator.accepting = False
                    self._wake_requested = True
                    self.touch()
                    return web.Response(status=503, text="Desktop activity cannot be verified")
            self._proxied_requests += 1
            self._active_requests += 1
        try:
            return await self._handle_request(request)
        finally:
            async with self._activity_lock:
                self._active_requests -= 1
                self._proxied_requests -= 1
                self.touch()
                if self._proxied_requests == 0:
                    try:
                        await self._coordinator.interlock.http_change(-1)
                    except (ClientError, OSError, TimeoutError, ValueError, InterlockError) as exc:
                        self._coordinator.accepting = False
                        log.error("[%s] Cannot clear durable HTTP activity: %s", self.cfg.name, exc)

    async def _handle_request(self, request: web.Request) -> web.StreamResponse:
        # Status API
        if request.path == "/wol-proxy/status":
            state = self._state
            if self._coordinator is not None:
                state = "ready" if self._coordinator.accepting else ("waking" if self._wake_requested else "sleeping")
            return web.json_response({"state": state, "node": self.cfg.name})

        # Find backend by Host header
        host = request.host.split(":")[0]  # strip port
        backend = self._host_map.get(host)
        if not backend:
            return web.Response(status=404, text=f"Unknown host: {host}")

        # Check node health
        try:
            node_ready = await self.check_node_health()
        except (ClientError, OSError, TimeoutError, ValueError, KeyError) as exc:
            log.warning("[%s] Cannot verify node readiness: %s", self.cfg.name, exc)
            return web.Response(status=503, text="Node readiness is unavailable")
        if not node_ready:
            if self._state == "ready":
                self._state = "sleeping"
            # Start waking in background if not already
            if self._state == "sleeping":
                self._state = "waking"
                asyncio.create_task(self.wake_and_wait())
            if request.method != "GET" or is_websocket_request(request):
                return web.Response(
                    status=503,
                    text="Backend is starting; retry this request shortly",
                    headers={"Retry-After": "5"},
                )
            # Return wake-up page
            from .wake_page import render_wake_page

            return web.Response(
                text=render_wake_page(backend.hostname),
                content_type="text/html",
            )

        target_host, target_port = backend.resolve_target(request.path)
        if not await self.check_backend_health(target_host, target_port):
            self.touch()
            return web.Response(
                status=503,
                text="Backend is starting; retry this request shortly",
                headers={"Retry-After": "5"},
            )

        # Node and requested backend are up — proxy the request
        self._state = "ready"
        self.touch()
        target = f"http://{target_host}:{target_port}{request.path_qs}"
        timeout = ClientTimeout(total=None, sock_connect=10, sock_read=None)
        self._active_requests += 1
        async with ClientSession(
            timeout=timeout, auto_decompress=False
        ) as session:
            try:
                if is_websocket_request(request):
                    return await proxy_websocket(request, target, timeout, self.touch)
                async with session.request(
                    method=request.method,
                    url=target,
                    headers=proxy_headers(request.headers),
                    data=request.content,
                    allow_redirects=False,
                ) as upstream:
                    resp = web.StreamResponse(
                        status=upstream.status,
                        headers=proxy_headers(
                            upstream.headers, strip_content_length=True
                        ),
                    )
                    content_length = upstream.headers.get("content-length")
                    if content_length:
                        resp.content_length = int(content_length)
                    try:
                        await resp.prepare(request)
                        async for chunk in upstream.content.iter_any():
                            self.touch()
                            await resp.write(chunk)
                        await resp.write_eof()
                    except (ConnectionResetError, ConnectionError):
                        log.info("[%s] Client disconnected", self.cfg.name)
                    except (ClientError, TimeoutError) as exc:
                        log.warning(
                            "[%s] Upstream disconnected during streaming: %s",
                            self.cfg.name,
                            exc,
                        )
                    return resp
            except (ClientError, TimeoutError) as exc:
                log.warning("[%s] Upstream request failed: %s", self.cfg.name, exc)
                return web.Response(status=502, text="Upstream service unavailable")
            finally:
                self._active_requests -= 1
                self.touch()
