"""Raw TCP SSH entry point: wake-on-connect proxying to sandbox hostPorts."""

import asyncio
import contextlib
import logging
import time
from dataclasses import dataclass, field
from typing import Callable

import aiohttp

from .config import SshTargetConfig
from .interlock import InterlockError, PermanentInterlockError
from .ssh_activity import SshActivity
from .wol import send_wol_packet

log = logging.getLogger("wol-proxy")

PROBE_TIMEOUT_SECONDS = 2
WAKE_POLL_SECONDS = 3
IDLE_CHECK_SECONDS = 30
SSH_CHUNK_SIZE = 32768
# Client bytes buffered while the node wakes; beyond this TCP backpressure applies.
MAX_EARLY_BYTES = 65536
# After one side half-closes, the other may keep sending while it stays active.
HALF_CLOSE_DRAIN_SECONDS = 30
CLOSE_TIMEOUT_SECONDS = 5
SHUTDOWN_GRACE_SECONDS = 5
# Backoff between retries of an interlock write that lost an optimistic-concurrency race.
CONFLICT_BACKOFF_SECONDS = (0.1, 0.2, 0.4, 0.8)
HTTP_CONFLICT = 409
# The idle watcher compares the durable counter with held sessions this often (ticks).
RECONCILE_EVERY_TICKS = 10


class _ClientGone(Exception):
    """The client disconnected before the endpoint became reachable."""


@dataclass(eq=False)
class _Session:
    last_activity: float
    # True while this session's claim is counted in the interlock.
    held: bool = False
    ended_at: float | None = None
    release_failures: int = 0
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    writers: list = field(default_factory=list)


class SshTargetListener:
    """Proxy raw SSH bytes to one sandbox endpoint, waking the node on connect.

    Every accepted session claims the shared interlock (``ssh_active``) so the
    power coordinator never suspends a node with an active session, and is
    mirrored in the per-target ``SshActivity`` so each node sleeps on its own
    sessions and idle threshold.

    Idleness is byte-based in both directions: SSH keepalives (ServerAlive /
    ClientAlive, herdr heartbeats) count as activity and keep the node awake.
    A session with no bytes for the idle threshold releases its claim while
    staying connected; the next byte in either direction re-acquires the claim
    before it is forwarded, and the connection is closed if that fails (for
    example while the node is suspending).

    A claim whose release fails is kept in a pending set and retried by the
    idle watcher until it succeeds, so a session never leaks its claim. A
    release that can never succeed (ownership lost, nothing to release) is
    logged once and dropped. A release interrupted by cancellation has an
    unknown outcome and is never retried blindly; the watcher's periodic
    reconcile repairs the shared counter instead.
    """

    def __init__(self, cfg: SshTargetConfig, interlock, *, activity: SshActivity,
                 connect=None, send_wol=None, sleep=None, clock=time.monotonic,
                 fail_closed: Callable[[], None] | None = None):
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
        self._fail_closed = fail_closed or (lambda: None)
        self.activity = activity
        self.activity.register(cfg.wol_mac, cfg.idle_timeout_minutes * 60)
        self._sessions: set[_Session] = set()
        # Finished sessions whose interlock release failed and must be retried.
        self._pending: set[_Session] = set()
        self._tasks: set[asyncio.Task] = set()
        self._wake_lock = asyncio.Lock()
        self._closing = False
        self._server = None

    async def _default_connect(self, host: str, port: int):
        reader, writer = await asyncio.wait_for(
            asyncio.open_connection(host, port), timeout=PROBE_TIMEOUT_SECONDS,
        )
        return reader, writer

    async def start(self) -> None:
        self._server = await asyncio.start_server(self._handle, "0.0.0.0", self.cfg.listen_port)

    async def close(self) -> None:
        """Stop accepting, end live sessions, and release every claim before returning.

        ``Server.wait_closed`` blocks until clients disconnect, so sessions are
        closed first.
        """
        if self._server is None:
            return
        self._closing = True
        self._server.close()
        self._server.close_clients()
        for session in list(self._sessions):
            for writer in session.writers:
                with contextlib.suppress(ConnectionError, OSError, RuntimeError):
                    writer.close()
        tasks = [task for task in self._tasks if not task.done()]
        if tasks:
            _, stragglers = await asyncio.wait(tasks, timeout=SHUTDOWN_GRACE_SECONDS)
            for task in stragglers:
                task.cancel()
            if stragglers:
                await asyncio.gather(*stragglers, return_exceptions=True)
        for session in [*self._sessions, *self._pending]:
            await self._release(session)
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
        deadline = self._clock() + self.cfg.wake_timeout_seconds
        conn = await self._try_connect()
        if conn is not None:
            return None, conn
        contended = self._wake_lock.locked()
        # One wake per target: concurrent sessions wait for the first one's result.
        async with self._wake_lock:
            if contended:
                conn = await self._try_connect()
                if conn is not None:
                    return None, conn
            if self._clock() < deadline:
                try:
                    await self._send_wol()
                except (OSError, RuntimeError, TimeoutError, ValueError) as exc:
                    return f"wol-proxy: failed to wake {self.cfg.name}: {exc}", None
                log.info("[%s] Waiting for node to wake (timeout: %ds)",
                         self.cfg.name, self.cfg.wake_timeout_seconds)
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

    async def _connect_watching_client(self, client_reader):
        """Wake and connect while watching the client.

        Bytes the client sends meanwhile (SSH clients speak first) are buffered
        and returned so they can be forwarded; a disconnect aborts the wait.
        Returns ``(error, endpoint, early_bytes)``.
        """
        early = bytearray()
        connecting = asyncio.create_task(self._await_endpoint())
        reading = None
        try:
            while True:
                if reading is None and len(early) < MAX_EARLY_BYTES:
                    reading = asyncio.create_task(client_reader.read(SSH_CHUNK_SIZE))
                waiting = {connecting} | ({reading} if reading is not None else set())
                await asyncio.wait(waiting, return_when=asyncio.FIRST_COMPLETED)
                if reading is not None and reading.done():
                    task, reading = reading, None
                    try:
                        data = task.result()
                    except (ConnectionError, OSError):
                        data = b""
                    if not data:
                        raise _ClientGone
                    early += data
                if connecting.done():
                    error, endpoint = connecting.result()
                    return error, endpoint, bytes(early)
        except BaseException:
            # Client gone, cancellation or any failure: never leak a connected endpoint.
            if connecting.done() and not connecting.cancelled() and connecting.exception() is None:
                _, endpoint = connecting.result()
                if endpoint is not None:
                    await self._close_writer(endpoint[1])
            raise
        finally:
            leftovers = [task for task in (reading, connecting) if task is not None and not task.done()]
            for task in leftovers:
                task.cancel()
            if leftovers:
                await asyncio.gather(*leftovers, return_exceptions=True)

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
            return
        with contextlib.suppress(Exception):
            await asyncio.wait_for(writer.wait_closed(), timeout=CLOSE_TIMEOUT_SECONDS)

    async def _interlock_call(self, call):
        """Run an interlock write, retrying optimistic-concurrency conflicts (HTTP 409)."""
        for delay in (*CONFLICT_BACKOFF_SECONDS, None):
            try:
                return await call()
            except aiohttp.ClientResponseError as exc:
                if exc.status != HTTP_CONFLICT or delay is None:
                    raise
                await self._sleep(delay)

    async def _acquire(self, session: _Session) -> bool:
        """Count this session in the interlock (a no-op when already held)."""
        async with session.lock:
            if session.held:
                return True
            return await self._acquire_locked(session)

    async def _acquire_locked(self, session: _Session) -> bool:
        """Acquire with ``session.lock`` held; fail closed when that cannot be verified."""
        try:
            with self.activity.in_flight():
                await self._interlock_call(self.interlock.ssh_acquire)
        except (InterlockError, aiohttp.ClientError, OSError, TimeoutError, ValueError) as exc:
            log.error("[%s] Cannot verify SSH activity: %s", self.cfg.name, exc)
        except Exception:
            log.exception("[%s] Unexpected error acquiring SSH activity", self.cfg.name)
        else:
            session.held = True
            self.activity.started(self.cfg.wol_mac)
            return True
        self._fail_closed()
        return False

    async def _release(self, session: _Session) -> bool:
        """Drop this session's claim exactly once; True when nothing remains held."""
        async with session.lock:
            return await self._release_locked(session)

    def _drop_claim(self, session: _Session, idle: bool) -> None:
        session.held = False
        self._pending.discard(session)
        self.activity.ended(self.cfg.wol_mac, at=session.last_activity if idle else session.ended_at)

    async def _release_locked(self, session: _Session, idle: bool = False) -> bool:
        """Release with ``session.lock`` held; ``idle`` backdates the end to last activity."""
        if not session.held:
            self._pending.discard(session)
            return True
        seen_activity = session.last_activity
        try:
            with self.activity.in_flight():
                await self._interlock_call(self.interlock.ssh_release)
        except asyncio.CancelledError:
            # The PUT may or may not have landed. Retrying could decrement twice, so
            # forget the claim; the periodic reconcile repairs the shared counter.
            log.warning("[%s] SSH release cancelled with unknown outcome", self.cfg.name)
            self._drop_claim(session, idle)
            raise
        except PermanentInterlockError as exc:
            log.error("[%s] Cannot release SSH activity, dropping it: %s", self.cfg.name, exc)
            if session.release_failures == 0:
                self._fail_closed()
            self._drop_claim(session, idle)
            return True
        except Exception as exc:
            log.error("[%s] Cannot release SSH activity (will retry): %s", self.cfg.name, exc)
            session.release_failures += 1
            if session.release_failures == 1:
                self._fail_closed()
            return False
        self._drop_claim(session, idle)
        if idle and session.last_activity != seen_activity:
            # Bytes arrived while the release was in flight; the session is not idle.
            await self._acquire_locked(session)
        return True

    async def _pump(self, session: _Session, source, sink) -> bool:
        """Copy bytes until EOF; True for a clean EOF, False when the session must end."""
        try:
            while True:
                data = await source.read(SSH_CHUNK_SIZE)
                if not data:
                    break
                session.last_activity = self._clock()
                if not await self._acquire(session):
                    return False
                sink.write(data)
                await sink.drain()
            if sink.can_write_eof():
                sink.write_eof()
        except (ConnectionError, OSError):
            return False
        return True

    async def _pipe(self, session: _Session, client_reader, client_writer, endpoint,
                    early: bytes) -> None:
        reader, writer = endpoint
        session.writers.append(writer)
        tasks = ()
        try:
            if early:
                writer.write(early)
                await writer.drain()
            tasks = (
                asyncio.create_task(self._pump(session, client_reader, writer)),  # client -> target
                asyncio.create_task(self._pump(session, reader, client_writer)),  # target -> client
            )
            pending = set(tasks)
            half_closed = False
            mark = session.last_activity
            while pending:
                done, pending = await asyncio.wait(
                    pending, return_when=asyncio.FIRST_COMPLETED,
                    timeout=HALF_CLOSE_DRAIN_SECONDS if half_closed else None,
                )
                if any(task.cancelled() or task.exception() is not None or task.result() is False
                       for task in done):
                    break
                if done:
                    half_closed = True
                elif session.last_activity == mark:
                    break  # the remaining direction has been silent for the drain window
                mark = session.last_activity
        except (ConnectionError, OSError) as exc:
            log.info("[%s] SSH upstream write failed: %s", self.cfg.name, exc)
        finally:
            for task in tasks:
                task.cancel()
            for result in await asyncio.gather(*tasks, return_exceptions=True):
                if isinstance(result, Exception):
                    log.error("[%s] SSH pump failed: %r", self.cfg.name, result)
            await self._close_writer(writer)

    async def _serve(self, session: _Session, client_reader, client_writer) -> None:
        if not await self._acquire(session):
            await self._reject(client_writer,
                               "wol-proxy: SSH activity cannot be verified; retry shortly")
            return
        try:
            error, endpoint, early = await self._connect_watching_client(client_reader)
        except _ClientGone:
            log.info("[%s] Client disconnected while waiting for the node", self.cfg.name)
            return
        if error is not None:
            await self._reject(client_writer, error)
            return
        await self._pipe(session, client_reader, client_writer, endpoint, early)

    async def _handle(self, client_reader, client_writer) -> None:
        peer = client_writer.get_extra_info("peername")
        task = asyncio.current_task()
        self._tasks.add(task)
        session = _Session(last_activity=self._clock(), writers=[client_writer])
        self._sessions.add(session)
        try:
            if self._closing:
                return
            log.info("[%s] SSH connection from %s", self.cfg.name, peer)
            await self._serve(session, client_reader, client_writer)
        except (OSError, RuntimeError, TimeoutError, ValueError) as exc:
            log.error("[%s] SSH session failed: %s", self.cfg.name, exc)
            await self._reject(client_writer, "wol-proxy: SSH session failed; retry")
        except Exception:
            log.exception("[%s] Unexpected SSH session failure", self.cfg.name)
        finally:
            session.ended_at = self._clock()
            self._sessions.discard(session)
            try:
                # The client is closed whether or not the interlock release works.
                await self._close_writer(client_writer)
            finally:
                released = False
                try:
                    released = await self._release(session)
                finally:
                    if not released and session.held:
                        self._pending.add(session)
                    self._tasks.discard(task)

    async def _watch_once(self) -> None:
        """Retry failed releases and release the claim of sessions idle past the threshold."""
        timeout = self.cfg.idle_timeout_minutes * 60
        for session in list(self._pending):
            try:
                await self._release(session)
            except Exception:
                log.exception("[%s] Retrying SSH release failed", self.cfg.name)
        for session in list(self._sessions):
            try:
                async with session.lock:
                    if session.held and self._clock() - session.last_activity >= timeout:
                        log.info("[%s] Releasing SSH session idle for %dm",
                                 self.cfg.name, self.cfg.idle_timeout_minutes)
                        await self._release_locked(session, idle=True)
            except Exception:
                log.exception("[%s] Idle check failed for an SSH session", self.cfg.name)

    async def _reconcile(self) -> None:
        """Repair skew between the durable counter and the sessions actually held."""
        try:
            result = await self.interlock.ssh_reconcile(self.activity.reconcile_count)
        except Exception as exc:
            log.error("[%s] Cannot reconcile SSH activity: %s", self.cfg.name, exc)
            return
        if result is not None and result[0] != result[1]:
            log.warning("[%s] SSH activity counter skew corrected: shared counter was %d, "
                        "%d sessions held", self.cfg.name, *result)

    async def idle_watcher(self) -> None:
        """Release idle claims, retry failed ones and reconcile; never dies on an exception."""
        ticks = 0
        while True:
            await self._sleep(IDLE_CHECK_SECONDS)
            ticks += 1
            try:
                await self._watch_once()
                if ticks % RECONCILE_EVERY_TICKS == 0:
                    await self._reconcile()
            except Exception:
                log.exception("[%s] SSH idle watcher iteration failed", self.cfg.name)
