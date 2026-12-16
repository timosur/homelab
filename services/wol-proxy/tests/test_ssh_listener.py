import asyncio
import unittest

from wol_proxy.config import SshTargetConfig
from wol_proxy.interlock import InterlockError
from wol_proxy.ssh import SshTargetListener
from wol_proxy.ssh_activity import SshActivity


class FakeInterlock:
    def __init__(self, acquire_error=None):
        self.acquire_error = acquire_error
        self.acquired = 0
        self.released = 0

    async def ssh_acquire(self):
        if self.acquire_error is not None:
            raise self.acquire_error
        self.acquired += 1

    async def ssh_reconcile(self, expected):
        return None

    async def ssh_release(self):
        self.released += 1


class FakeTarget:
    """Local TCP stand-in for the sandbox sshd endpoint: banner + echo."""

    def __init__(self):
        self.connections = 0
        self._server = None
        self._writers = []

    async def stop_connections(self):
        for writer in self._writers:
            writer.close()

    async def start(self):
        async def handler(reader, writer):
            self.connections += 1
            self._writers.append(writer)
            try:
                writer.write(b"SSH-2.0-fake\r\n")
                await writer.drain()
                while True:
                    data = await reader.read(4096)
                    if not data:
                        break
                    writer.write(data)
                    await writer.drain()
            except (ConnectionError, OSError):
                pass
            try:
                writer.close()
            except (ConnectionError, OSError):
                pass

        self._server = await asyncio.start_server(handler, "127.0.0.1", 0)

    async def stop(self):
        if self._server is not None:
            self._server.close()
            await self._server.wait_closed()

    def port(self):
        return self._server.sockets[0].getsockname()[1]


class FakeConnect:
    """Callable stand-in for TCP connect; reachable only once a target is set."""

    def __init__(self):
        self.calls = 0
        self.target = None

    async def __call__(self, host, port):
        self.calls += 1
        if self.target is None:
            raise OSError("connection refused")
        return await asyncio.open_connection("127.0.0.1", self.target.port())


class FakeTime:
    def __init__(self):
        self.now = 0.0

    def clock(self):
        return self.now

    async def sleep(self, seconds):
        self.now += seconds
        await asyncio.sleep(0)


def target_cfg(**overrides):
    defaults = dict(
        name="desktop", listen_port=0, target_host="127.0.0.1", target_port=9,
        wol_mac="aa:bb:cc:dd:ee:ff", wol_host="wol-host", wake_timeout_seconds=30,
        idle_timeout_minutes=30, ssh_user="timosur", ssh_key_path="/secrets/ssh-key",
    )
    defaults.update(overrides)
    return SshTargetConfig(**defaults)


async def wait_for_release(interlock, count, timeout=2.0):
    deadline = asyncio.get_running_loop().time() + timeout
    while interlock.released < count:
        if asyncio.get_running_loop().time() >= deadline:
            break
        await asyncio.sleep(0.02)


class SshTargetListenerTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.interlock = FakeInterlock()
        self.time = FakeTime()
        self.wol_calls = []

    def listener(self, connect, send_wol=None, **cfg_overrides):
        return SshTargetListener(
            target_cfg(**cfg_overrides), self.interlock, connect=connect,
            send_wol=send_wol, sleep=self.time.sleep, clock=self.time.clock,
            activity=SshActivity(clock=self.time.clock),
        )

    async def connect_client(self, listener):
        return await asyncio.wait_for(
            asyncio.open_connection("127.0.0.1", listener.listen_port), timeout=5)

    async def test_wakes_node_then_proxies_bytes(self):
        target = FakeTarget()
        self.addAsyncCleanup(target.stop)
        connect = FakeConnect()

        async def send_wol():
            self.wol_calls.append(True)
            await target.start()
            connect.target = target

        listener = self.listener(connect, send_wol)
        await listener.start()
        self.addAsyncCleanup(listener.close)
        reader, writer = await self.connect_client(listener)
        self.addAsyncCleanup(writer.close)
        banner = await asyncio.wait_for(reader.read(64), timeout=5)
        self.assertEqual(banner, b"SSH-2.0-fake\r\n")
        writer.write(b"hello")
        await writer.drain()
        self.assertEqual(await asyncio.wait_for(reader.read(64), timeout=5), b"hello")
        self.assertEqual(self.wol_calls, [True])
        self.assertEqual(target.connections, 1)
        self.assertEqual(self.interlock.acquired, 1)
        writer.close()
        await wait_for_release(self.interlock, 1)
        self.assertEqual(self.interlock.released, 1)

    async def test_unreachable_endpoint_times_out_with_client_error(self):
        connect = FakeConnect()

        async def send_wol():
            self.wol_calls.append(True)

        listener = self.listener(connect, send_wol)
        await listener.start()
        self.addAsyncCleanup(listener.close)
        reader, writer = await self.connect_client(listener)
        self.addAsyncCleanup(writer.close)
        data = await asyncio.wait_for(reader.read(256), timeout=5)
        self.assertIn(b"did not become reachable within 30s", data)
        self.assertEqual(self.wol_calls, [True])
        self.assertEqual(self.interlock.acquired, 1)
        self.assertEqual(self.interlock.released, 1)

    async def test_wake_failure_is_client_visible_and_releases_claim(self):
        connect = FakeConnect()

        async def send_wol():
            raise RuntimeError("Wake-on-LAN command failed")

        listener = self.listener(connect, send_wol)
        await listener.start()
        self.addAsyncCleanup(listener.close)
        reader, writer = await self.connect_client(listener)
        self.addAsyncCleanup(writer.close)
        data = await asyncio.wait_for(reader.read(256), timeout=5)
        self.assertIn(b"failed to wake desktop", data)
        self.assertEqual(connect.calls, 1)
        self.assertEqual(self.interlock.acquired, 1)
        self.assertEqual(self.interlock.released, 1)

    async def test_disconnect_releases_exactly_once_per_session(self):
        target = FakeTarget()
        self.addAsyncCleanup(target.stop)
        await target.start()
        connect = FakeConnect()
        connect.target = target
        listener = self.listener(connect)
        await listener.start()
        self.addAsyncCleanup(listener.close)

        for expected in (1, 2):
            reader, writer = await self.connect_client(listener)
            self.addAsyncCleanup(writer.close)
            await asyncio.wait_for(reader.read(64), timeout=5)
            writer.close()
            await wait_for_release(self.interlock, expected)
        self.assertEqual(self.interlock.acquired, 2)
        self.assertEqual(self.interlock.released, 2)

    async def test_idle_session_releases_claim_without_double_release(self):
        target = FakeTarget()
        self.addAsyncCleanup(target.stop)
        await target.start()
        connect = FakeConnect()
        connect.target = target
        listener = self.listener(connect)
        await listener.start()
        self.addAsyncCleanup(listener.close)
        reader, writer = await self.connect_client(listener)
        self.addAsyncCleanup(writer.close)
        await asyncio.wait_for(reader.read(64), timeout=5)

        watcher = asyncio.create_task(listener.idle_watcher())
        try:
            await wait_for_release(self.interlock, 1)
        finally:
            watcher.cancel()
        self.assertEqual(self.interlock.released, 1)
        # The connection is still open; disconnecting must not release twice.
        writer.close()
        await asyncio.sleep(0.1)
        self.assertEqual(self.interlock.released, 1)
        self.assertEqual(self.interlock.acquired, 1)

    async def test_interlock_failure_rejects_without_touching_target(self):
        interlock = FakeInterlock(acquire_error=InterlockError("ownership was lost"))
        connect = FakeConnect()
        listener = SshTargetListener(target_cfg(), interlock, connect=connect,
                                     send_wol=lambda: None, sleep=self.time.sleep,
                                     clock=self.time.clock,
                                     activity=SshActivity(clock=self.time.clock))
        await listener.start()
        self.addAsyncCleanup(listener.close)
        reader, writer = await self.connect_client(listener)
        self.addAsyncCleanup(writer.close)
        data = await asyncio.wait_for(reader.read(256), timeout=5)
        self.assertIn(b"cannot be verified", data)
        self.assertEqual(connect.calls, 0)
        self.assertEqual(interlock.acquired, 0)
        self.assertEqual(interlock.released, 0)


if __name__ == "__main__":
    unittest.main()