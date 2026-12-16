"""Coordinator-level SSH idle handling: per-target blocking and power-guard suspend."""

import asyncio
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock

from test_interlock import FakeKubernetes
from test_pool import monitor
from wol_proxy.coordinator import SleepCoordinator
from wol_proxy.interlock import Interlock, InterlockError
from wol_proxy.pool import PoolMonitor, PoolPowerClient
from wol_proxy.ssh_activity import SshActivity

DESKTOP, GPU = "30:9c:23:8a:30:e3", "2c:f0:5d:05:9d:80"
SSH_IDLE = 30 * 60


class Clock:
    def __init__(self):
        self.now = 10_000.0

    def __call__(self):
        return self.now


def proxy():
    return SimpleNamespace(
        _wake_requested=False, _active_requests=0, _activity_lock=asyncio.Lock(),
        idle_seconds=301, cfg=SimpleNamespace(idle_timeout_minutes=5), touch=lambda: None,
    )


class PoolSshTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.first, self.second = monitor("desktop"), monitor("gpu")
        self.clients = [SimpleNamespace(call=AsyncMock()), SimpleNamespace(call=AsyncMock())]
        self.kubernetes = FakeKubernetes()
        self.interlock = Interlock(self.kubernetes)
        self.clock = Clock()
        self.ssh = SshActivity(clock=self.clock)
        for key in (DESKTOP, GPU):
            self.ssh.register(key, SSH_IDLE)
        self.coordinator = SleepCoordinator(
            proxy(), PoolMonitor((self.first, self.second)), self.interlock,
            PoolPowerClient(self.clients), AsyncMock(),
            ssh_activity=self.ssh, worker_keys=(DESKTOP, GPU),
        )
        self.coordinator.proxy.idle_seconds = 301
        # The SSH idle threshold has elapsed for both targets since registration.
        self.clock.now += SSH_IDLE

    def suspended(self):
        return [bool(client.call.await_args_list and client.call.await_args_list[-1].args[0] == "suspend")
                for client in self.clients]

    async def hold_session(self, key):
        await self.interlock.ssh_acquire()
        self.ssh.started(key)

    async def test_gpu_session_does_not_keep_the_desktop_awake(self):
        await self.hold_session(GPU)
        await self.coordinator.tick()
        self.assertEqual(self.suspended(), [True, False])
        self.assertEqual([call.args[0] for call in self.clients[1].call.await_args_list], [])
        self.assertEqual(self.kubernetes.data["phase"], "suspending")

    async def test_desktop_session_does_not_keep_the_gpu_awake(self):
        await self.hold_session(DESKTOP)
        await self.coordinator.tick()
        self.assertEqual(self.suspended(), [False, True])

    async def test_sessions_on_both_targets_block_all_suspension(self):
        await self.hold_session(DESKTOP)
        await self.hold_session(GPU)
        await self.coordinator.tick()
        for client in self.clients:
            client.call.assert_not_awaited()
        self.assertEqual(self.kubernetes.data["phase"], "idle")

    async def test_target_waits_ssh_idle_threshold_after_last_session_ends(self):
        await self.hold_session(GPU)
        await self.interlock.ssh_release()
        self.ssh.ended(GPU)
        await self.coordinator.tick()
        # The desktop slept; the GPU session ended only now and must keep waiting.
        self.first.node_ready.return_value = False
        self.assertEqual(self.suspended(), [True, False])
        self.coordinator.last_pool_sleep_attempt = float("-inf")
        self.clock.now += SSH_IDLE - 1
        await self.coordinator.tick()
        self.assertEqual(self.suspended(), [True, False])
        self.coordinator.last_pool_sleep_attempt = float("-inf")
        self.clock.now += 1
        await self.coordinator.tick()
        self.assertEqual(self.suspended(), [True, True])

    async def test_ssh_idle_target_suspends_through_power_guard_fence(self):
        await self.coordinator.tick()
        for client in self.clients:
            self.assertEqual([call.args[0] for call in client.call.await_args_list], ["fence", "suspend"])
        self.assertEqual(self.interlock.epoch, 2)


class PoolWithoutTrackerTests(unittest.IsolatedAsyncioTestCase):
    async def test_ssh_active_keeps_pool_awake_without_per_target_state(self):
        first, second = monitor("desktop"), monitor("gpu")
        clients = [SimpleNamespace(call=AsyncMock()), SimpleNamespace(call=AsyncMock())]
        interlock = Interlock(FakeKubernetes())
        coordinator = SleepCoordinator(proxy(), PoolMonitor((first, second)), interlock,
                                       PoolPowerClient(clients), AsyncMock())
        await interlock.ssh_acquire()
        try:
            await coordinator.tick()
        except InterlockError:
            pass  # Failing closed is acceptable; suspending is not.
        for client in clients:
            self.assertNotIn("suspend", [call.args[0] for call in client.call.await_args_list])


class FallbackWarningTests(unittest.IsolatedAsyncioTestCase):
    def coordinator(self, **kwargs):
        return SleepCoordinator(proxy(), SimpleNamespace(), Interlock(FakeKubernetes()),
                                SimpleNamespace(), AsyncMock(), **kwargs)

    def test_scalar_fallback_with_open_sessions_warns_once(self):
        coordinator = self.coordinator()
        with self.assertLogs("wol-proxy", "WARNING") as logs:
            self.assertEqual(coordinator._ssh_idle({"ssh_active": 1}, 2), (False, False))
            coordinator._ssh_idle({"ssh_active": 1}, 2)
        self.assertEqual(len(logs.output), 1)
        self.assertIn("shared ssh_active counter", logs.output[0])

    def test_no_warning_without_sessions_when_ssh_is_not_configured(self):
        coordinator = self.coordinator()
        with self.assertNoLogs("wol-proxy", "WARNING"):
            self.assertEqual(coordinator._ssh_idle({"ssh_active": 0}, 2), (True, True))

    def test_worker_key_count_mismatch_warns_even_without_sessions(self):
        coordinator = self.coordinator(ssh_activity=SshActivity(), worker_keys=(DESKTOP,))
        with self.assertLogs("wol-proxy", "WARNING") as logs:
            self.assertEqual(coordinator._ssh_idle({"ssh_active": 0}, 2), (True, True))
        self.assertIn("1 worker keys for 2 workers", logs.output[0])


class SingleNodeSshTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.kubernetes = FakeKubernetes()
        self.interlock = Interlock(self.kubernetes)
        self.clock = Clock()
        self.ssh = SshActivity(clock=self.clock)
        self.ssh.register(DESKTOP, SSH_IDLE)
        node = SimpleNamespace(
            any_workload=AsyncMock(return_value=False), node_ready=AsyncMock(return_value=True),
            node_lease_revision=AsyncMock(side_effect=["lease-1", "lease-2"]),
            has_gated_pods=AsyncMock(return_value=False), release_gates=AsyncMock(),
            verify_admission=AsyncMock(),
        )
        self.power = SimpleNamespace(call=AsyncMock())
        self.coordinator = SleepCoordinator(
            proxy(), node, self.interlock, self.power, AsyncMock(),
            ssh_activity=self.ssh, worker_keys=(DESKTOP,),
        )
        self.coordinator.proxy.idle_seconds = 0
        await self.coordinator.tick()
        await self.coordinator.tick()
        self.assertTrue(self.coordinator.accepting)
        self.coordinator.proxy.idle_seconds = 301

    def operations(self):
        return [call.args[0] for call in self.power.call.await_args_list]

    async def test_idle_ssh_target_suspends_through_power_guard(self):
        self.clock.now += SSH_IDLE
        await self.coordinator.tick()
        self.assertEqual(self.operations(), ["fence", "suspend"])
        self.assertEqual(self.kubernetes.data["phase"], "suspending")

    async def test_recent_ssh_session_blocks_suspend_until_threshold(self):
        self.clock.now += SSH_IDLE - 1
        await self.coordinator.tick()
        self.assertEqual(self.operations(), ["fence"])
        self.assertEqual(self.kubernetes.data["phase"], "idle")
        self.clock.now += 1
        await self.coordinator.tick()
        self.assertEqual(self.operations(), ["fence", "suspend"])

    async def test_active_ssh_session_blocks_suspend_after_threshold(self):
        await self.interlock.ssh_acquire()
        self.ssh.started(DESKTOP)
        self.clock.now += SSH_IDLE * 3
        await self.coordinator.tick()
        self.assertEqual(self.operations(), ["fence"])
        self.assertEqual(self.kubernetes.data["phase"], "idle")


if __name__ == "__main__":
    unittest.main()
