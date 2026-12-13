"""Raw TCP SSH entry point: wake-on-connect proxying to sandbox hostPorts."""

import asyncio
import logging
import time

from .config import SshTargetConfig
from .interlock import InterlockError
from .wol import send_wol_packet

log = logging.getLogger("wol-proxy")

PROBE_TIMEOUT_SECONDS = 2
WAKE_POLL_SECONDS = 3
IDLE_CHECK_SECONDS = 30
SSH_CHUNK_SIZE = 32768


class SshTargetListener:
    """Proxy raw SSH bytes to one sandbox endpoint, waking the node on connect.

    Every accepted session claims the shared interlock (``ssh_active``) so the
    power coordinator never suspends a node with an active session. A session
    that stays byte-idle past the configured threshold has its claim released
    even while connected, which lets the coordinator suspend the idle node;
    the release is terminal for that session.
    """

    def __init__(self, cfg: SshTargetConfig, interlock, *, connect=None, send_wol=None,
                 sleep=None, clock=time.monotonic):
        self.cfg = cfg
        self.interlock = interlock
        self._connect = connect or self._default_connect
        if send_wol is None:
            async def send_wol():
                await send_wol_packet(cfg.wol_mac, cfg.name, cfg.wol_host,
                                      cfg.ssh_user, cfg.ssh_key_path, cfg.wol_broadcast)
            self._send_wol = send_wol
        else:
            self._send_wol = send_wol
        self._sleep = sleep or asyncio.sleep
        self._clock = clock
        self._sessions: list[dict] = []
        self._server = None

    async def _default_connect(self, host: str, port: int):
        reader, writer = await asyncio.wait_for(
            asyncio.open_connection(host, port), timeout=PROBE_TIMEOUT_SECONDS,
        )
        return reader, writer

    async def start(self) -> None:
        self._server = await asyncio.start_server(self._handle, "0.0.0.0", self.cfg.listen_port)

    async def close(self) -> None:
        if self._server is not None:
            self._server.close()
            await self._server.wait_closed()

    @property
    def listen_port(self) -> int:
        return self._server.sockets[0].getsockname()[1]

    async def _try_connect(self):
        try:
            return await self._connect(self.cfg.target_host, self.cfg.target_port)
        except (OSError, TimeoutError, ValueError):
            return None

    async def _await_endpoint(self):
        """Return ``(error, endpoint)``; exactly one of the two is None."""
        conn = await self._try_connect()
        if conn is not None:
            return None, conn
        try:
            await self._send_wol()
        except (OSError, RuntimeError, TimeoutError, ValueError) as exc:
            return f"wol-proxy: failed to wake {self.cfg.name}: {exc}", None
        log.info("[%s] Waiting for node to wake (timeout: %ds)",
                 self.cfg.name, self.cfg.wake_timeout_seconds)
        deadline = self._clock() + self.cfg.wake_timeout_seconds
        while self._clock() < deadline:
            await self._sleep(WAKE_POLL_SECONDS)
            conn = await self._try_connect()
            if conn is not None:
                log.info("[%s] Node is awake; proxying SSH", self.cfg.name)
                return None, conn
        return (
            f"wol-proxy: {self.cfg.name} did not become reachable within "
            f"{self.cfg.wake_timeout_seconds}s",
            None,
        )

    async def _reject(self, client_writer, message: str) -> None:
        log.warning("[%s] Rejecting SSH connection: %s", self.cfg.name, message)
        try:
            client_writer.write((message + "\r\n").encode())
            await client_writer.drain()
        except (ConnectionError, OSError):
            pass

    async def _close_writer(self, writer) -> None:
        try:
            writer.close()
        except (ConnectionError, OSError):
            pass

    async def _release(self, session: dict) -> None:
        if session["released"]:
            return
        session["released"] = True
        try:
            await self.interlock.ssh_release()
        except (InterlockError, OSError, TimeoutError, ValueError) as exc:
            session["released"] = False
            log.error("[%s] Cannot release SSH activity: %s", self.cfg.name, exc)

    async def _pipe(self, client_reader, client_writer, endpoint, session: dict) -> None:
        reader, writer = endpoint

        async def pump(source, sink) -> None:
            try:
                while True:
                    data = await source.read(SSH_CHUNK_SIZE)
                    if not data:
                        break
                    session["last_activity"] = self._clock()
                    sink.write(data)
                    await sink.drain()
            except (ConnectionError, OSError):
                pass

        tasks = (
            asyncio.create_task(pump(client_reader, writer)),  # client -> target
            asyncio.create_task(pump(reader, client_writer)),  # target -> client
        )
        try:
            done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for task in pending:
                task.cancel()
            await asyncio.gather(*done, *pending, return_exceptions=True)
        finally:
            await self._close_writer(writer)

    async def _handle(self, client_reader, client_writer) -> None:
        peer = client_writer.get_extra_info("peername")
        log.info("[%s] SSH connection from %s", self.cfg.name, peer)
        try:
            await self.interlock.ssh_acquire()
        except (InterlockError, OSError, TimeoutError, ValueError) as exc:
            log.error("[%s] Cannot verify SSH activity: %s", self.cfg.name, exc)
            await self._reject(client_writer,
                               "wol-proxy: SSH activity cannot be verified; retry shortly")
            await self._close_writer(client_writer)
            return
        session = {"last_activity": self._clock(), "released": False}
        self._sessions.append(session)
        try:
            error, endpoint = await self._await_endpoint()
            if error is not None:
                await self._reject(client_writer, error)
                return
            await self._pipe(client_reader, client_writer, endpoint, session)
        except (OSError, RuntimeError, TimeoutError, ValueError) as exc:
            log.error("[%s] SSH session failed: %s", self.cfg.name, exc)
            await self._reject(client_writer, "wol-proxy: SSH session failed; retry")
        finally:
            if session in self._sessions:
                self._sessions.remove(session)
            await self._release(session)
            await self._close_writer(client_writer)

    async def idle_watcher(self) -> None:
        """Release the interlock claim of sessions idle past the threshold."""
        timeout = self.cfg.idle_timeout_minutes * 60
        while True:
            await self._sleep(IDLE_CHECK_SECONDS)
            now = self._clock()
            for session in list(self._sessions):
                if not session["released"] and now - session["last_activity"] >= timeout:
                    log.info("[%s] Releasing SSH session idle for %dm",
                             self.cfg.name, self.cfg.idle_timeout_minutes)
                    await self._release(session)