"""SSH listener session lifecycle: claims, failures, retries, shutdown and half-close."""

import asyncio
import time
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock

import aiohttp

from test_ssh_listener import FakeConnect, FakeTarget, FakeTime, target_cfg
from wol_proxy.interlock import InterlockError, PermanentInterlockError
from wol_proxy.ssh import SshTargetListener
from wol_proxy.ssh_activity import SshActivity

GPU_MAC, DESKTOP_MAC = "2c:f0:5d:05:9d:80", "30:9c:23:8a:30:e3"


def http_error(status):
    return aiohttp.ClientResponseError(SimpleNamespace(real_url="http://kubernetes"), (), status=status)


class ProgrammableInterlock:
    def __init__(self):
        self.active = self.acquired = self.released = 0
        self.acquire_errors, self.release_errors = [], []
        self.release_attempts = 0
        self.release_gate = None  # set to an Event to hold ssh_release open
        self.release_entered = asyncio.Event()

    async def ssh_reconcile(self, expected):
        wanted = expected()
        if wanted is None:
            return None
        found, self.active = self.active, wanted
        return found, wanted

    async def ssh_acquire(self):
        if self.acquire_errors:
            raise self.acquire_errors.pop(0)
        self.active += 1
        self.acquired += 1

    async def ssh_release(self):
        self.release_attempts += 1
        self.release_entered.set()
        if self.release_gate is not None:
            await self.release_gate.wait()
        if self.release_errors:
            raise self.release_errors.pop(0)
        self.active -= 1
        self.released += 1


async def eventually(predicate, timeout=3.0):
    deadline = asyncio.get_running_loop().time() + timeout
    while not predicate():
        if asyncio.get_running_loop().time() >= deadline:
            raise AssertionError("condition not reached")
        await asyncio.sleep(0.01)


async def read_until_eof(reader, timeout=3):
    return await asyncio.wait_for(reader.read(-1), timeout=timeout)


class SessionTestCase(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.interlock = ProgrammableInterlock()
        self.time = FakeTime()
        self.fail_closed = []
        self.activity = SshActivity(clock=self.time.clock)
        self.target = FakeTarget()
        self.addAsyncCleanup(self.target.stop)
        await self.target.start()
        self.connect = FakeConnect()
        self.connect.target = self.target

    async def make_listener(self, connect=None, **kwargs):
        cfg_overrides = dict(wol_mac=GPU_MAC)
        cfg_overrides.update(kwargs.pop("cfg", {}))
        defaults = dict(
            send_wol=AsyncMock(), sleep=self.time.sleep, clock=self.time.clock,
            activity=self.activity, fail_closed=lambda: self.fail_closed.append(True),
        )
        defaults.update(kwargs)
        listener = SshTargetListener(
            target_cfg(**cfg_overrides), self.interlock,
            connect=connect or self.connect, **defaults,
        )
        await listener.start()
        self.addAsyncCleanup(listener.close)
        return listener

    async def client(self, listener):
        reader, writer = await asyncio.wait_for(
            asyncio.open_connection("127.0.0.1", listener.listen_port), timeout=5)
        self.addCleanup(writer.close)
        return reader, writer

    async def open_session(self, listener):
        reader, writer = await self.client(listener)
        self.assertEqual(await asyncio.wait_for(reader.readline(), 5), b"SSH-2.0-fake\r\n")
        return reader, writer


class ClaimFailureTests(SessionTestCase):
    async def test_http_error_on_acquire_rejects_client_and_fails_closed(self):
        self.interlock.acquire_errors = [http_error(500)]
        listener = await self.make_listener()
        reader, writer = await self.client(listener)
        self.assertIn(b"cannot be verified", await read_until_eof(reader))
        self.assertEqual(self.connect.calls, 0)
        self.assertEqual(self.fail_closed, [True])
        self.assertEqual(self.interlock.active, 0)

    async def test_acquire_conflict_is_retried_with_backoff(self):
        self.interlock.acquire_errors = [http_error(409), http_error(409)]
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.assertEqual(self.interlock.acquired, 1)
        self.assertEqual(self.fail_closed, [])
        self.assertGreater(self.time.now, 0)  # backoff slept between attempts
        writer.close()
        await eventually(lambda: self.interlock.released == 1)

    async def test_release_conflict_is_retried_then_succeeds(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.interlock.release_errors = [http_error(409)]
        writer.close()
        await eventually(lambda: self.interlock.released == 1)
        self.assertEqual(self.interlock.release_attempts, 2)
        self.assertEqual(self.fail_closed, [])


class ReleaseFailureTests(SessionTestCase):
    async def test_failed_release_closes_client_and_is_retried_by_the_watcher(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.interlock.release_errors = [InterlockError("ownership was lost"), OSError("api down")]
        # Close the upstream so the session ends from the server side.
        await self.target.stop_connections()
        self.assertEqual(await read_until_eof(reader), b"")  # server side closed despite failing release
        writer.close()
        await eventually(lambda: self.interlock.release_attempts >= 1)
        self.assertEqual(self.interlock.released, 0)
        self.assertEqual(self.interlock.active, 1)
        self.assertEqual(self.fail_closed, [True])
        self.assertFalse(self.activity.is_idle(GPU_MAC))  # claim still counted

        await listener._watch_once()  # second failure
        self.assertEqual(self.interlock.released, 0)
        await listener._watch_once()  # succeeds
        self.assertEqual(self.interlock.released, 1)
        self.assertEqual(self.interlock.active, 0)
        await listener._watch_once()
        self.assertEqual(self.interlock.release_attempts, 3)  # exactly one successful release

    async def test_unexpected_release_exception_still_closes_the_client(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.interlock.release_errors = [KeyError("unexpected")]
        writer.close()
        await eventually(lambda: self.interlock.release_attempts == 1)
        await listener._watch_once()
        self.assertEqual(self.interlock.released, 1)


class WatcherTests(SessionTestCase):
    async def test_watcher_keeps_running_after_an_exception(self):
        listener = await self.make_listener()
        listener._watch_once = AsyncMock(side_effect=[RuntimeError("boom"), None, None])
        watcher = asyncio.create_task(listener.idle_watcher())
        self.addCleanup(watcher.cancel)
        await eventually(lambda: listener._watch_once.await_count >= 3)
        self.assertFalse(watcher.done())

    async def test_one_failing_session_does_not_block_others(self):
        listener = await self.make_listener()
        await self.open_session(listener)
        await self.open_session(listener)
        self.time.now += 31 * 60
        original = listener._release_locked
        calls = []

        async def flaky(session, idle=False):
            calls.append(session)
            if len(calls) == 1:
                raise RuntimeError("boom")
            return await original(session, idle)

        listener._release_locked = flaky
        await listener._watch_once()
        self.assertEqual(len(calls), 2)
        self.assertEqual(self.interlock.released, 1)


class IdleResumeTests(SessionTestCase):
    async def test_idle_release_then_resumed_traffic_reacquires_before_forwarding(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.time.now += 31 * 60
        await listener._watch_once()
        self.assertEqual((self.interlock.released, self.interlock.active), (1, 0))
        self.assertTrue(self.activity.is_idle(GPU_MAC))

        writer.write(b"resume")
        await writer.drain()
        self.assertEqual(await asyncio.wait_for(reader.read(64), 5), b"resume")
        self.assertEqual((self.interlock.acquired, self.interlock.active), (2, 1))
        self.assertFalse(self.activity.is_idle(GPU_MAC))
        writer.close()
        await eventually(lambda: self.interlock.released == 2)
        self.assertEqual(self.interlock.active, 0)

    async def test_failed_reacquire_closes_the_connection_without_forwarding(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.time.now += 31 * 60
        await listener._watch_once()
        self.interlock.acquire_errors = [InterlockError("suspending")]
        writer.write(b"resume")
        await writer.drain()
        self.assertEqual(await read_until_eof(reader), b"")
        self.assertEqual(self.interlock.active, 0)
        self.assertEqual(self.fail_closed, [True])
        self.assertEqual(self.interlock.released, 1)  # nothing left to release twice

    async def test_any_bytes_including_keepalives_count_as_activity(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        for _ in range(3):
            self.time.now += 29 * 60
            writer.write(b"keepalive")
            await writer.drain()
            await asyncio.wait_for(reader.read(64), 5)
            await listener._watch_once()
        self.assertEqual(self.interlock.released, 0)
        self.assertEqual(self.interlock.active, 1)


class PerTargetTests(SessionTestCase):
    async def test_sessions_on_different_targets_are_tracked_separately(self):
        gpu = await self.make_listener()
        await self.make_listener(cfg=dict(name="desktop", wol_mac=DESKTOP_MAC))
        reader, writer = await self.open_session(gpu)
        self.time.now += 31 * 60
        self.assertFalse(self.activity.is_idle(GPU_MAC))
        self.assertTrue(self.activity.is_idle(DESKTOP_MAC))
        writer.close()
        await eventually(lambda: self.interlock.released == 1)
        self.assertFalse(self.activity.is_idle(GPU_MAC))  # waits a full threshold again
        self.time.now += 30 * 60
        self.assertTrue(self.activity.is_idle(GPU_MAC))

    async def test_idle_release_is_dated_to_last_activity(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.time.now += 31 * 60
        await listener._watch_once()
        self.assertTrue(self.activity.is_idle(GPU_MAC))


class ConcurrencyTests(SessionTestCase):
    async def test_concurrent_sessions_share_one_wake_and_each_hold_a_claim(self):
        wakes = []

        async def send_wol():
            wakes.append(True)
            await asyncio.sleep(0.05)
            self.connect.target = self.target

        self.connect.target = None
        listener = await self.make_listener(send_wol=send_wol)
        sessions = await asyncio.gather(self.open_session(listener), self.open_session(listener))
        self.assertEqual(len(wakes), 1)
        self.assertEqual((self.interlock.acquired, self.interlock.active), (2, 2))
        sessions[0][1].close()
        await eventually(lambda: self.interlock.released == 1)
        self.assertFalse(self.activity.is_idle(GPU_MAC))  # the other session is still open
        sessions[1][1].close()
        await eventually(lambda: self.interlock.released == 2)
        self.assertEqual(self.interlock.active, 0)


class DisconnectTests(SessionTestCase):
    async def test_client_disconnect_during_wake_releases_claim_and_stops_waiting(self):
        self.connect.target = None
        wakes = []

        async def send_wol():
            wakes.append(True)

        listener = await self.make_listener(
            send_wol=send_wol, sleep=lambda seconds: asyncio.sleep(0.02), clock=time.monotonic,
        )
        reader, writer = await self.client(listener)
        writer.write(b"SSH-2.0-OpenSSH_9\r\n")  # clients speak first, before the wake completes
        await writer.drain()
        await eventually(lambda: self.interlock.acquired == 1 and wakes)
        writer.close()
        await eventually(lambda: self.interlock.released == 1)
        calls = self.connect.calls
        await asyncio.sleep(0.2)
        self.assertEqual(self.connect.calls, calls)  # wake polling stopped
        self.assertEqual(wakes, [True])

    async def test_bytes_sent_during_wake_reach_the_target_in_order(self):
        self.connect.target = None
        received = []

        async def handler(reader, writer):
            received.append(await reader.read(64))
            writer.close()

        server = await asyncio.start_server(handler, "127.0.0.1", 0)
        self.addCleanup(server.close)
        port = server.sockets[0].getsockname()[1]

        async def connect(host, port_):
            if not wake_done.is_set():
                raise OSError("refused")
            return await asyncio.open_connection("127.0.0.1", port)

        wake_done = asyncio.Event()

        async def send_wol():
            await asyncio.sleep(0)

        listener = await self.make_listener(
            connect=connect, send_wol=send_wol, sleep=lambda seconds: asyncio.sleep(0.02),
            clock=time.monotonic,
        )
        reader, writer = await self.client(listener)
        writer.write(b"SSH-2.0-early\r\n")
        await writer.drain()
        await asyncio.sleep(0.1)
        wake_done.set()
        await eventually(lambda: received)
        self.assertEqual(received, [b"SSH-2.0-early\r\n"])

    async def test_upstream_failure_after_reachable_closes_client_and_releases_once(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        await self.target.stop_connections()
        self.assertEqual(await read_until_eof(reader), b"")
        writer.close()
        await eventually(lambda: self.interlock.released == 1)
        self.assertEqual((self.interlock.acquired, self.interlock.released), (1, 1))

    async def test_upstream_reset_closes_client_and_releases_once(self):
        async def handler(reader, writer):
            writer.write(b"SSH-2.0-reset\r\n")
            await writer.drain()
            writer.transport.abort()

        server = await asyncio.start_server(handler, "127.0.0.1", 0)
        self.addCleanup(server.close)
        port = server.sockets[0].getsockname()[1]

        async def connect(host, port_):
            return await asyncio.open_connection("127.0.0.1", port)

        listener = await self.make_listener(connect=connect)
        reader, writer = await self.client(listener)
        await read_until_eof(reader)
        writer.close()
        await eventually(lambda: self.interlock.released == 1)
        self.assertEqual(self.interlock.acquired, 1)


class HalfCloseTests(SessionTestCase):
    async def test_client_half_close_still_delivers_the_remaining_reply(self):
        async def handler(reader, writer):
            writer.write(b"hello\n")
            await writer.drain()
            data = await reader.read(-1)  # until the client's EOF
            writer.write(b"reply:" + data)
            await writer.drain()
            writer.close()

        server = await asyncio.start_server(handler, "127.0.0.1", 0)
        self.addCleanup(server.close)
        port = server.sockets[0].getsockname()[1]

        async def connect(host, port_):
            return await asyncio.open_connection("127.0.0.1", port)

        listener = await self.make_listener(connect=connect)
        reader, writer = await self.client(listener)
        self.assertEqual(await asyncio.wait_for(reader.readline(), 5), b"hello\n")
        writer.write(b"request")
        writer.write_eof()
        self.assertEqual(await read_until_eof(reader), b"reply:request")
        writer.close()
        await eventually(lambda: self.interlock.released == 1)

    async def test_half_closed_session_ends_when_the_peer_stays_silent(self):
        listener = await self.make_listener()
        import wol_proxy.ssh as ssh_module
        original = ssh_module.HALF_CLOSE_DRAIN_SECONDS
        ssh_module.HALF_CLOSE_DRAIN_SECONDS = 0.1
        self.addCleanup(setattr, ssh_module, "HALF_CLOSE_DRAIN_SECONDS", original)
        silent = []

        async def handler(reader, writer):
            silent.append(writer)
            await asyncio.sleep(30)

        server = await asyncio.start_server(handler, "127.0.0.1", 0)
        self.addCleanup(server.close)
        port = server.sockets[0].getsockname()[1]

        async def connect(host, port_):
            return await asyncio.open_connection("127.0.0.1", port)

        listener._connect = connect
        reader, writer = await self.client(listener)
        await eventually(lambda: self.interlock.acquired == 1 and silent)
        writer.write_eof()
        await eventually(lambda: self.interlock.released == 1)


class ShutdownTests(SessionTestCase):
    async def test_close_with_active_sessions_releases_claims_and_returns(self):
        listener = await self.make_listener()
        first = await self.open_session(listener)
        second = await self.open_session(listener)
        self.assertEqual(self.interlock.active, 2)
        await asyncio.wait_for(listener.close(), timeout=10)
        self.assertEqual((self.interlock.released, self.interlock.active), (2, 0))
        for reader, _ in (first, second):
            self.assertEqual(await read_until_eof(reader), b"")

    async def test_close_retries_pending_releases_once(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.interlock.release_errors = [OSError("api down")]
        writer.close()
        await eventually(lambda: self.interlock.release_attempts == 1)
        await asyncio.wait_for(listener.close(), timeout=10)
        self.assertEqual(self.interlock.released, 1)


class ReacquireRaceTests(SessionTestCase):
    async def test_bytes_wait_for_an_in_progress_idle_release_then_reacquire(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.time.now += 31 * 60
        self.interlock.release_gate = asyncio.Event()
        self.addCleanup(self.interlock.release_gate.set)
        watcher = asyncio.create_task(listener._watch_once())
        await asyncio.wait_for(self.interlock.release_entered.wait(), 5)

        writer.write(b"resume")
        await writer.drain()
        # The release is still in flight: the byte must not be forwarded without a claim.
        with self.assertRaises(TimeoutError):
            await asyncio.wait_for(reader.read(64), 0.3)

        self.interlock.release_gate.set()
        await watcher
        self.assertEqual(await asyncio.wait_for(reader.read(64), 5), b"resume")
        self.assertEqual((self.interlock.acquired, self.interlock.active), (2, 1))
        self.assertFalse(self.activity.is_idle(GPU_MAC))
        self.assertEqual(self.activity.total_active(), 1)

    async def test_activity_during_a_release_reacquires_instead_of_marking_the_node_idle(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        session = next(iter(listener._sessions))
        self.time.now += 31 * 60
        self.interlock.release_gate = asyncio.Event()
        self.addCleanup(self.interlock.release_gate.set)
        watcher = asyncio.create_task(listener._watch_once())
        await asyncio.wait_for(self.interlock.release_entered.wait(), 5)
        session.last_activity = self.time.now  # a byte arrived while the PUT was in flight
        self.interlock.release_gate.set()
        await watcher
        self.assertTrue(session.held)
        self.assertEqual((self.interlock.acquired, self.interlock.active), (2, 1))
        self.assertFalse(self.activity.is_idle(GPU_MAC))


class CancelledReleaseTests(SessionTestCase):
    async def test_cancelled_release_is_not_blindly_retried(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        session = next(iter(listener._sessions))
        self.interlock.release_gate = asyncio.Event()
        self.addCleanup(self.interlock.release_gate.set)
        task = asyncio.create_task(listener._release(session))
        await asyncio.wait_for(self.interlock.release_entered.wait(), 5)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertNotIn(session, listener._pending)
        self.assertFalse(session.held)
        self.time.now += 31 * 60
        await listener._watch_once()
        self.assertEqual(self.interlock.release_attempts, 1)  # the unknown outcome is not decremented twice

    async def test_reconcile_repairs_the_counter_after_a_cancelled_release(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        session = next(iter(listener._sessions))
        self.interlock.release_gate = asyncio.Event()
        self.addCleanup(self.interlock.release_gate.set)
        task = asyncio.create_task(listener._release(session))
        await asyncio.wait_for(self.interlock.release_entered.wait(), 5)
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
        self.assertEqual(self.interlock.active, 1)  # the PUT never landed in this fake
        await listener._reconcile()
        self.assertEqual(self.interlock.active, 0)


class PermanentReleaseFailureTests(SessionTestCase):
    async def test_permanent_release_error_is_logged_once_and_dropped(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.interlock.release_errors = [PermanentInterlockError("no SSH activity to release")]
        with self.assertLogs("wol-proxy", "ERROR") as logs:
            writer.close()
            await eventually(lambda: self.interlock.release_attempts == 1)
            await eventually(lambda: not listener._sessions)
            await listener._watch_once()
            await listener._watch_once()
        self.assertEqual(self.interlock.release_attempts, 1)
        self.assertEqual(len([line for line in logs.output if "Cannot release" in line]), 1)
        self.assertEqual(listener._pending, set())
        self.assertEqual(self.fail_closed, [True])
        self.assertEqual(self.activity.total_active(), 0)

    async def test_transient_release_failures_fail_closed_only_on_the_first(self):
        listener = await self.make_listener()
        reader, writer = await self.open_session(listener)
        self.interlock.release_errors = [OSError("a"), OSError("b"), OSError("c")]
        writer.close()
        await eventually(lambda: self.interlock.release_attempts == 1)
        await listener._watch_once()
        await listener._watch_once()
        self.assertEqual(self.interlock.release_attempts, 3)
        self.assertEqual(self.fail_closed, [True])
        await listener._watch_once()
        self.assertEqual(self.interlock.released, 1)


class EndpointCleanupTests(SessionTestCase):
    async def test_connected_endpoint_is_closed_when_the_wait_is_cancelled_after_connect(self):
        closed = []

        class Endpoint:
            def close(self):
                closed.append(True)

            async def wait_closed(self):
                pass

        listener = await self.make_listener()

        async def connected():
            return None, (object(), Endpoint())

        class CancelledReader:
            async def read(self, size):
                raise asyncio.CancelledError

        listener._await_endpoint = connected
        with self.assertRaises(asyncio.CancelledError):
            await listener._connect_watching_client(CancelledReader())
        self.assertEqual(closed, [True])


class ReconcileTests(SessionTestCase):
    async def test_reconcile_corrects_a_skewed_shared_counter(self):
        listener = await self.make_listener()
        await self.open_session(listener)
        self.interlock.active = 3
        with self.assertLogs("wol-proxy", "WARNING") as logs:
            await listener._reconcile()
        self.assertEqual(self.interlock.active, 1)
        self.assertTrue(any("skew" in line for line in logs.output))

    async def test_reconcile_is_skipped_while_an_interlock_call_is_in_flight(self):
        listener = await self.make_listener()
        await self.open_session(listener)
        self.interlock.active = 3
        with self.activity.in_flight():
            await listener._reconcile()
        self.assertEqual(self.interlock.active, 3)

    async def test_reconcile_failure_does_not_escape(self):
        listener = await self.make_listener()
        self.interlock.ssh_reconcile = AsyncMock(side_effect=PermanentInterlockError("ownership was lost"))
        await listener._reconcile()

    async def test_watcher_reconciles_periodically(self):
        import wol_proxy.ssh as ssh_module
        self.addCleanup(setattr, ssh_module, "RECONCILE_EVERY_TICKS", ssh_module.RECONCILE_EVERY_TICKS)
        ssh_module.RECONCILE_EVERY_TICKS = 2
        listener = await self.make_listener()
        listener._watch_once = AsyncMock()
        listener._reconcile = AsyncMock()
        watcher = asyncio.create_task(listener.idle_watcher())
        self.addCleanup(watcher.cancel)
        await eventually(lambda: listener._reconcile.await_count >= 2)
        self.assertGreaterEqual(listener._watch_once.await_count, 4)


if __name__ == "__main__":
    unittest.main()
