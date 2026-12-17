import asyncio
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import yaml

from test_pool_wiring import worker
from wol_proxy.config import (BackendConfig, Config, NodeGroupConfig, SandboxPoolConfig,
                              SshTargetConfig, load_config)
from wol_proxy.server import build_proxies, build_ssh_listeners, cancel_tasks
from wol_proxy.ssh_activity import SshActivity

DESKTOP_MAC, GPU_MAC = "00:11:22:33:44:55", "00:11:22:33:44:66"


def ssh_target(name, mac, port):
    return SshTargetConfig(name=name, listen_port=port, target_host=f"{name}-node", target_port=2222,
                           wol_mac=mac, wol_host="relay", ssh_user="wake")


class SshWiringTests(unittest.TestCase):
    def setUp(self):
        environment = patch.dict(os.environ, {"KUBERNETES_SERVICE_HOST": "kubernetes"})
        environment.start()
        self.addCleanup(environment.stop)
        backend = BackendConfig(name="ollama", listen_port=11434, target_host="gpu-host",
                                target_port=11434, wol_mac=GPU_MAC)
        group = NodeGroupConfig(
            name="workers", listen_port=8080, wol_mac=DESKTOP_MAC, ssh_user="wake",
            suspend_host="desktop-host", sandbox_namespace="sandboxes", sandbox_instance="factory",
            kubernetes_node="desktop", sandbox_admission_enabled=True, sandbox_power_interlock_enabled=True,
            sandbox_pool=SandboxPoolConfig([worker("desktop", "desktop-host"), worker("gpu", "gpu-host")],
                                           ["ollama"]),
        )
        self.groups, _ = build_proxies(Config([backend], [group]))

    def test_listeners_share_per_target_state_with_the_coordinator(self):
        config = Config(ssh_targets=[ssh_target("desktop", DESKTOP_MAC, 2202),
                                     ssh_target("gpu", GPU_MAC.upper(), 2201)])
        listeners = build_ssh_listeners(config, self.groups)
        coordinator = self.groups[0]._coordinator
        self.assertEqual([listener.cfg.name for listener in listeners], ["desktop", "gpu"])
        self.assertIsInstance(coordinator.ssh_activity, SshActivity)
        for listener in listeners:
            self.assertIs(listener.activity, coordinator.ssh_activity)
            self.assertIs(listener.interlock, coordinator.interlock)
            self.assertTrue(coordinator.ssh_activity.is_registered(listener.cfg.wol_mac))

    def test_failed_interlock_write_closes_the_http_gate(self):
        listeners = build_ssh_listeners(Config(ssh_targets=[ssh_target("gpu", GPU_MAC, 2201)]), self.groups)
        coordinator = self.groups[0]._coordinator
        coordinator.accepting = True
        listeners[0]._fail_closed()
        self.assertFalse(coordinator.accepting)

    def test_target_outside_the_interlocked_workers_is_rejected(self):
        config = Config(ssh_targets=[ssh_target("other", "00:11:22:33:44:99", 2203)])
        with self.assertRaises(ValueError):
            build_ssh_listeners(config, self.groups)

    def test_targets_require_exactly_one_interlocked_group(self):
        with self.assertRaises(ValueError):
            build_ssh_listeners(Config(ssh_targets=[ssh_target("gpu", GPU_MAC, 2201)]), [])

    def test_deployed_config_maps_every_ssh_target_to_a_pool_worker(self):
        root = Path(__file__).resolve().parents[3]
        manifest = yaml.safe_load((root / "apps/wol-proxy/configmap.yaml").read_text())
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "config.yaml"
            path.write_text(manifest["data"]["config.yaml"])
            config = load_config(str(path))
        groups, _ = build_proxies(config)
        listeners = build_ssh_listeners(config, groups)
        # shortcut: the gpu target is removed while homelab-gpu is down; expect it back with the pool.
        self.assertEqual({listener.cfg.name for listener in listeners}, {"desktop"})


class CancelTasksTests(unittest.IsolatedAsyncioTestCase):
    async def test_waits_for_cancelled_tasks_to_finish_their_cleanup(self):
        finished = []

        async def worker():
            try:
                await asyncio.sleep(30)
            except asyncio.CancelledError:
                await asyncio.sleep(0.05)  # e.g. an interlock write completing
                finished.append(True)
                raise

        task = asyncio.create_task(worker())
        await asyncio.sleep(0)
        await cancel_tasks([task])
        self.assertEqual(finished, [True])
        self.assertTrue(task.done())

    async def test_tolerates_tasks_that_already_failed(self):
        async def broken():
            raise RuntimeError("boom")

        task = asyncio.create_task(broken())
        await asyncio.sleep(0)
        await cancel_tasks([task])


if __name__ == "__main__":
    unittest.main()
