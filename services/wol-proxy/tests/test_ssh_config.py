import tempfile
import unittest
from pathlib import Path

import yaml

from wol_proxy.config import load_config

VALID_TARGET = {
    "name": "desktop",
    "listenPort": 2202,
    "targetHost": "192.168.2.241",
    "targetPort": 2222,
    "wolMac": "30:9c:23:8a:30:e3",
    "wolHost": "192.168.2.100",
    "sshUser": "timosur",
}


class SshTargetConfigTests(unittest.TestCase):
    def load(self, raw):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "config.yaml"
            path.write_text(yaml.safe_dump(raw))
            return load_config(str(path))

    def test_absent_ssh_targets_stay_inert(self):
        config = self.load({})
        self.assertEqual(config.ssh_targets, [])

    def test_valid_target_parses_with_defaults(self):
        config = self.load({"sshTargets": [VALID_TARGET]})
        target = config.ssh_targets[0]
        self.assertEqual(target.name, "desktop")
        self.assertEqual(target.listen_port, 2202)
        self.assertEqual(target.target_host, "192.168.2.241")
        self.assertEqual(target.target_port, 2222)
        self.assertEqual(target.wol_mac, "30:9c:23:8a:30:e3")
        self.assertEqual(target.wol_host, "192.168.2.100")
        self.assertEqual(target.wol_broadcast, "192.168.2.255")
        self.assertEqual(target.wake_timeout_seconds, 300)
        self.assertEqual(target.idle_timeout_minutes, 30)
        self.assertEqual(target.ssh_user, "timosur")
        self.assertEqual(target.ssh_key_path, "/secrets/ssh-key")

    def test_explicit_overrides_parse(self):
        entry = dict(VALID_TARGET, wolBroadcast="10.0.0.255", wakeTimeoutSeconds=60,
                     idleTimeoutMinutes=5, sshKeyPath="/run/key")
        target = self.load({"sshTargets": [entry]}).ssh_targets[0]
        self.assertEqual(target.wol_broadcast, "10.0.0.255")
        self.assertEqual(target.wake_timeout_seconds, 60)
        self.assertEqual(target.idle_timeout_minutes, 5)
        self.assertEqual(target.ssh_key_path, "/run/key")

    def test_required_fields_are_enforced(self):
        for field in ("name", "listenPort", "targetHost", "targetPort", "wolMac", "wolHost", "sshUser"):
            entry = dict(VALID_TARGET)
            del entry[field]
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.load({"sshTargets": [entry]})

    def test_ports_must_be_port_numbers(self):
        for field in ("listenPort", "targetPort"):
            for value in (0, -1, 70000, "2202", True, None):
                with self.subTest(field=field, value=value), self.assertRaises(ValueError):
                    self.load({"sshTargets": [dict(VALID_TARGET, **{field: value})]})

    def test_timeouts_must_be_positive_integers(self):
        for field in ("wakeTimeoutSeconds", "idleTimeoutMinutes"):
            for value in (0, -5, "30", True):
                with self.subTest(field=field, value=value), self.assertRaises(ValueError):
                    self.load({"sshTargets": [dict(VALID_TARGET, **{field: value})]})

    def test_duplicate_targets_and_listener_collisions_are_rejected(self):
        second = dict(VALID_TARGET, name="gpu", listenPort=2201, targetHost="192.168.2.47",
                      wolMac="2C:F0:5D:05:9D:80")
        with self.assertRaises(ValueError):
            self.load({"sshTargets": [VALID_TARGET, dict(second, name="desktop")]})
        with self.assertRaises(ValueError):
            self.load({"sshTargets": [VALID_TARGET, dict(second, name="gpu2", targetHost="192.168.2.241",
                                                    wolMac="2c:f0:5d:05:9d:81")]})
        with self.assertRaises(ValueError):
            self.load({"sshTargets": [VALID_TARGET, dict(second, wolMac="30:9C:23:8A:30:E3")]})
        with self.assertRaises(ValueError):
            self.load({"sshTargets": [VALID_TARGET, second],
                       "backends": [dict(name="other", listenPort=2202, targetHost="h",
                                         targetPort=1, wolMac="aa:bb:cc:dd:ee:ff")]})
        # A distinct, fully valid second target is accepted.
        config = self.load({"sshTargets": [VALID_TARGET, second]})
        self.assertEqual([target.name for target in config.ssh_targets], ["desktop", "gpu"])

    def test_non_mapping_entries_are_rejected(self):
        with self.assertRaises(ValueError):
            self.load({"sshTargets": ["desktop"]})


if __name__ == "__main__":
    unittest.main()