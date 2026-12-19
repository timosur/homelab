import os
import subprocess
import unittest
from pathlib import Path

# The host guard lives outside the Python package; resolve power_command.sh next
# to this test's parent directory (services/wol-proxy/host/).
HOST_DIR = Path(__file__).resolve().parents[1]


class ForcedCommandTests(unittest.TestCase):
    def run_command(self, command):
        script = HOST_DIR / "power_command.sh"
        env = dict(os.environ, SSH_ORIGINAL_COMMAND=command)
        return subprocess.run(["/bin/sh", str(script)], env=env, capture_output=True, check=False)

    def test_refuses_unrelated_sudo_and_shell_commands(self):
        for command in (
            "sudo -n /usr/local/sbin/dark-factory-power-guard complete",
            "sh -c id",
            "sudo -n /usr/local/sbin/dark-factory-power-guard init",
            "sudo -n /usr/local/sbin/dark-factory-power-guard fence 1 a b; id",
        ):
            self.assertNotEqual(self.run_command(command).returncode, 0)
