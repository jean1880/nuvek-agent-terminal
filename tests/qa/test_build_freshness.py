import os
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def check():
    """Runs cargo check on the app and returns what cargo printed."""
    command = ["cargo", "check", "--locked", "--no-default-features"]
    return subprocess.run(command, cwd=ROOT, capture_output=True, text=True, check=True).stderr


def rebuilt(output):
    """Returns whether cargo built the app again."""
    return any(line.split()[:2] == [verb, "agent-terminal"] for line in output.splitlines() for verb in ("Checking", "Compiling"))


class BuildFreshness(unittest.TestCase):
    """What makes cargo build the app again."""

    def test_nothing_changed_builds_nothing(self):
        """A second check of the same tree leaves the app alone."""
        check()
        self.assertFalse(rebuilt(check()))

    def test_a_changed_resource_builds_again(self):
        """A newer icon, or a newer app icon, is picked up."""
        for resource in (next((ROOT / "assets" / "icons").rglob("*.svg")), ROOT / "assets" / "ca.nuvek.AgentTerminal.svg"):
            check()
            before = resource.stat()
            try:
                os.utime(resource)
                self.assertTrue(rebuilt(check()), resource)
            finally:
                os.utime(resource, ns=(before.st_atime_ns, before.st_mtime_ns))


if __name__ == "__main__":
    unittest.main()
