import json
import os
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
RUNNER = ROOT / "tools" / "display_parts.py"


def alive(pid):
    """Returns whether a process still runs, counting a zombie as ended."""
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
    except FileNotFoundError:
        return False


def listing(selected):
    """Returns the nextest list JSON for a number of selected tests and one left out."""
    cases = {f"t{number}": {"filter-match": {"status": "matches"}} for number in range(selected)}
    cases["other"] = {"filter-match": {"status": "mismatch"}}
    return json.dumps({"rust-suites": {"pkg": {"testcases": cases}}})


def ran(count):
    """Returns a shell command printing the summary of a run of some tests."""
    return f'echo "     Summary [ 0.1s] {count} tests run: {count} passed"'


class DisplayParts(unittest.TestCase):
    """The parallel runner, with a shell script standing in for nextest."""

    def setUp(self):
        """Makes a scratch folder for one run."""
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)

    def start(self, script, parts=3, selected=3, extra=(), options=()):
        """Starts the runner over a stand-in whose run mode gets the part as its last argument."""
        stub = self.root / "stub.sh"
        stub.write_text(f'if [ "$2" = list ]; then echo "$@" > {self.root}/listed; '
                        f"echo {shlex.quote(listing(selected))}; exit; fi\n"
                        f"for part; do :; done\n{script}\n")
        command = [sys.executable, str(RUNNER), "--parts", str(parts), "--home", str(self.root / "home"),
                   "--logs", str(self.root / "logs"), "--config", str(self.root / "none"), "--wrapper", "", *options,
                   "--", "sh", str(stub), "nextest", "run", *extra]
        return subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def test_a_failing_part_fails_the_run_and_is_named(self):
        """One part failing fails the run, and names the part and its test."""
        script = ('case "$part" in count:2/3) echo "        FAIL [   0.1s] (1/1) pkg module::broken"; exit 100;; esac\n'
                  + ran(1))
        run = self.start(script)
        _, errors = run.communicate(timeout=30)
        self.assertEqual(run.returncode, 1)
        self.assertIn("FAILED part 2/3 (status 100", errors)
        self.assertIn("pkg module::broken", errors)
        self.assertNotIn("part 1/3", errors)

    def test_each_part_has_its_own_xdg_and_runtime_folder(self):
        """No two parts share an XDG directory."""
        script = f'echo "$XDG_CONFIG_HOME $XDG_RUNTIME_DIR" >> {self.root}/seen\n' + ran(1)
        run = self.start(script)
        run.communicate(timeout=30)
        self.assertEqual(run.returncode, 0)
        seen = [line.split() for line in (self.root / "seen").read_text().splitlines()]
        self.assertEqual(len({config for config, _ in seen}), 3)
        self.assertEqual(len({runtime for _, runtime in seen}), 3)
        self.assertFalse(any(os.path.exists(runtime) for _, runtime in seen))

    def test_a_part_that_runs_nothing_by_mistake_fails_the_run(self):
        """The parts must add up to the tests nextest selected."""
        run = self.start('case "$part" in count:2/3) exit 0;; esac\n' + ran(1))
        output, _ = run.communicate(timeout=30)
        self.assertEqual(run.returncode, 1)
        self.assertIn("nextest selected 3 tests; the parts ran 2", output)

    def test_an_empty_part_passes_when_the_sum_is_right(self):
        """Fewer tests than parts is not a failure."""
        run = self.start(f'case "$part" in count:3/3) {ran(0)};; *) {ran(1)};; esac', selected=2)
        output, _ = run.communicate(timeout=30)
        self.assertEqual(run.returncode, 0)
        self.assertIn("nextest selected 2 tests; the parts ran 2", output)

    def test_a_run_where_nothing_was_selected_fails(self):
        """A filter that matches no test is not a pass."""
        run = self.start(ran(0), selected=0)
        run.communicate(timeout=30)
        self.assertEqual(run.returncode, 1)

    def test_a_selection_of_another_size_than_expected_fails_before_running(self):
        """The caller's count and nextest's must agree."""
        run = self.start(f"touch {self.root}/started\n" + ran(1), options=("--expect", "4"))
        _, errors = run.communicate(timeout=30)
        self.assertEqual(run.returncode, 1)
        self.assertIn("expected 4 tests, but nextest selects 3", errors)
        self.assertFalse((self.root / "started").exists())

    def test_the_listing_gets_the_filters_and_not_the_run_flags(self):
        """The tests are listed with the same selection the parts run."""
        extra = ["--retries", "2", "--no-fail-fast", "--no-tests=pass", "-E", "test(x)", "--run-ignored", "only"]
        run = self.start(ran(1), extra=extra)
        run.communicate(timeout=30)
        self.assertEqual((self.root / "listed").read_text().split(),
                         ["nextest", "list", "-E", "test(x)", "--run-ignored", "only", "--message-format", "json"])

    def test_interrupting_leaves_no_process_behind(self):
        """A signal to the runner ends every process each part started."""
        pids = self.root / "pids"
        run = self.start(f"sleep 60 & echo $! >> {pids}; wait", parts=2)
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline and (not pids.exists() or len(pids.read_text().split()) < 2):
            time.sleep(0.05)
        run.send_signal(signal.SIGINT)
        run.communicate(timeout=30)
        self.assertEqual(run.returncode, 128 + signal.SIGINT)
        self.assertFalse([pid for pid in pids.read_text().split() if alive(pid)])


class CiTarget(unittest.TestCase):
    """make test-ci, with stand-ins for the container engine and the make inside it."""

    def run_target(self, junit):
        """Runs the container command of test-ci on the host over a report holding some text."""
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        for name in ("source", "work", "bin"):
            (root / name).mkdir()
        engine = root / "engine"
        engine.write_text('#!/bin/sh\n[ "$1" = run ] || exit 0\n'
                          'while [ "$1" != -c ]; do shift; done\n'
                          f'cd {root}/work && PATH={root}/bin:$PATH '
                          f'sh -c "$(printf %s "$2" | sed s,/src,{root}/source,)"\n')
        inner = root / "bin" / "make"
        inner.write_text("#!/bin/sh\nmkdir -p target/nextest/ci\n"
                         f"printf %s {shlex.quote(junit)} > target/nextest/ci/junit.xml\n")
        engine.chmod(0o755)
        inner.chmod(0o755)
        outer = ("MAKEFLAGS", "MFLAGS", "MAKELEVEL", "ARGS", "T")
        env = {key: value for key, value in os.environ.items() if key not in outer}
        command = [shutil.which("make"), "-C", str(ROOT), "test-ci", "T=x", f"CONTAINER={engine}", "ARGS=--no-tests=pass"]
        return subprocess.run(command, env=env, capture_output=True, text=True, timeout=30)

    def test_a_run_where_nothing_matched_fails_whatever_the_flags_say(self):
        """An empty report is not a pass."""
        run = self.run_target('<testsuites tests="0"></testsuites>')
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("no test matched", run.stdout + run.stderr)

    def test_a_run_with_a_test_passes(self):
        """A report naming a test passes."""
        run = self.run_target('<testsuites><testcase name="x"/></testsuites>')
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)


if __name__ == "__main__":
    unittest.main()
