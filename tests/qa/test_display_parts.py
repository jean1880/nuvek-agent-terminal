import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

RUNNER = Path(__file__).resolve().parents[2] / "tools" / "display_parts.py"


def alive(pid):
    """Returns whether a process still runs, counting a zombie as ended."""
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
    except FileNotFoundError:
        return False


class DisplayParts(unittest.TestCase):
    """The parallel runner, with a shell script standing in for the test command."""

    def setUp(self):
        """Makes a scratch folder for one run."""
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)

    def start(self, script, parts=3):
        """Starts the runner over a shell script that gets the part as its last argument."""
        command = [sys.executable, str(RUNNER), "--parts", str(parts), "--home", str(self.root / "home"),
                   "--logs", str(self.root / "logs"), "--config", str(self.root / "none"), "--wrapper", "",
                   "--", "sh", "-c", script, "sh"]
        return subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def test_a_failing_part_fails_the_run_and_is_named(self):
        """One part's failure is the run's, and names the part and its test."""
        script = ('case "$2" in count:2/3) echo "        FAIL [   0.1s] (1/1) pkg module::broken"; exit 100;; esac;'
                  'echo "     Summary [ 0.1s] 1 test run: 1 passed"')
        run = self.start(script)
        _, errors = run.communicate(timeout=30)
        self.assertEqual(run.returncode, 1)
        self.assertIn("FAILED part 2/3 (status 100", errors)
        self.assertIn("pkg module::broken", errors)
        self.assertNotIn("part 1/3", errors)

    def test_each_part_has_its_own_home_and_runtime_folder(self):
        """No two parts share an XDG directory."""
        script = 'echo "$XDG_CONFIG_HOME $XDG_RUNTIME_DIR" >> "' + str(self.root) + '/seen"; echo "Summary [ 0s] 1 test run"'
        run = self.start(script)
        run.communicate(timeout=30)
        self.assertEqual(run.returncode, 0)
        seen = [line.split() for line in (self.root / "seen").read_text().splitlines()]
        self.assertEqual(len({config for config, _ in seen}), 3)
        self.assertEqual(len({runtime for _, runtime in seen}), 3)
        self.assertFalse(any(os.path.exists(runtime) for _, runtime in seen))

    def test_a_run_where_nothing_ran_fails(self):
        """A filter that matches no test is not a pass."""
        run = self.start("true")
        run.communicate(timeout=30)
        self.assertEqual(run.returncode, 1)

    def test_interrupting_leaves_no_process_behind(self):
        """A signal to the runner ends every process each part started."""
        pids = self.root / "pids"
        run = self.start(f'sleep 60 & echo $! >> "{pids}"; wait', parts=2)
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline and (not pids.exists() or len(pids.read_text().split()) < 2):
            time.sleep(0.05)
        run.send_signal(signal.SIGINT)
        run.communicate(timeout=30)
        self.assertEqual(run.returncode, 128 + signal.SIGINT)
        self.assertFalse([pid for pid in pids.read_text().split() if alive(pid)])


if __name__ == "__main__":
    unittest.main()
