import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import sandbox_tests

PROFILE = ROOT / ".config" / "sandbox-seccomp.json"
DOCKER_DEFAULT = "2ebf3bdba229d3d972cfc3721001306de96cc5113a14b29cb510c2edd91ca84a"
NEW_USER_NAMESPACE = 0x10000000
ENGINE = """#!/bin/sh
state=$(dirname "$0")
echo "$*" >> "$state/calls"
case "$1" in
build) cat > /dev/null; touch "$state/image" ;;
run)
  touch "$state/box"
  if read -r go; then
    touch "$state/tested"
    while [ -e "$state/hang" ] && [ -e "$state/box" ]; do sleep 0.05; done
  fi
  [ -e "$state/stuck" ] || rm -f "$state/box"
  exit "$(cat "$state/status")" ;;
inspect) [ -e "$state/box" ] && echo true ;;
cp) cat > "$state/copied.tar" ;;
ps) if [ -e "$state/box" ]; then echo box; fi ;;
rm) [ -e "$state/stuck" ] || rm -f "$state/box" ;;
images) if [ -e "$state/image" ]; then echo image; fi ;;
image) rm -f "$state/image" ;;
esac
"""
ARCHIVER = """#!/bin/sh
for last; do :; done
echo archive > "$last"
"""


class SandboxProfile(unittest.TestCase):
    """The rights of the container that runs the merge queue's sandbox tests."""

    def test_it_is_dockers_default_and_three_rules(self):
        """The profile allows what bubblewrap needs beside Docker's own list, and nothing else."""
        profile = json.loads(PROFILE.read_text())
        added = profile["syscalls"][-3:]
        del profile["syscalls"][-3:]
        digest = hashlib.sha256(json.dumps(profile, sort_keys=True).encode()).hexdigest()
        self.assertEqual(digest, DOCKER_DEFAULT)
        self.assertEqual([rule["names"] for rule in added],
                         [["clone"], ["unshare"], ["mount", "pivot_root", "umount2"]])
        clone, unshare = (rule["args"] for rule in added[:2])
        self.assertEqual(clone, [{"index": 0, "value": NEW_USER_NAMESPACE, "valueTwo": NEW_USER_NAMESPACE,
                                  "op": "SCMP_CMP_MASKED_EQ"}])
        self.assertEqual(unshare, [{"index": 0, "value": NEW_USER_NAMESPACE, "op": "SCMP_CMP_EQ"}])

    def test_the_container_has_these_rights_only(self):
        """The container gets these rights and limits, and no CI job passes more."""
        self.assertEqual(list(sandbox_tests.RIGHTS), [
            "--network", "none", "--user", "1000:1000", "--cap-drop", "ALL",
            "--security-opt", "no-new-privileges",
            "--security-opt", f"seccomp={PROFILE}",
            "--security-opt", "systempaths=unconfined",
        ])
        memory = str(sandbox_tests.MEMORY)
        self.assertEqual(list(sandbox_tests.LIMITS), [
            "--memory", memory, "--memory-swap", memory, "--pids-limit", str(sandbox_tests.PROCESSES)])
        for workflow in (ROOT / ".github" / "workflows").glob("*.yml"):
            self.assertNotIn("--privileged", workflow.read_text(), workflow.name)


class SandboxRun(unittest.TestCase):
    """The runner, with shell scripts standing in for the container engine and cargo."""

    def setUp(self):
        """Makes a small project, in a folder whose name needs quoting, and the stand-ins."""
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.state = Path(scratch.name) / "state"
        self.state.mkdir()
        self.project = Path(scratch.name).resolve() / "it's $(a) folder"
        for name in ("tools", ".config", "src", "target", "fuzz/target", ".git"):
            (self.project / name).mkdir(parents=True)
        self.runner = self.project / "tools" / "sandbox_tests.py"
        shutil.copy(ROOT / "tools" / "sandbox_tests.py", self.runner)
        for name in (".config/ci.Containerfile", "src/main.rs", "target/built", "fuzz/target/built", ".git/config", ".env"):
            (self.project / name).write_text(name)
        for name, script in (("engine", ENGINE), ("archiver", ARCHIVER)):
            (self.state / name).write_text(script)
            (self.state / name).chmod(0o755)
        (self.state / "status").write_text("0")

    def start(self):
        """Starts the runner."""
        return subprocess.Popen([
            sys.executable, "-B", str(self.runner), "--engine", str(self.state / "engine"), "--image", "base", "--nextest", "1",
            "--", str(self.state / "archiver")], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def finish(self, run):
        """Waits for the runner and returns its status and its errors."""
        _, errors = run.communicate(timeout=90)
        return run.returncode, errors

    def assert_nothing_left(self):
        """Checks that the container, the image and the folder are gone."""
        self.assertFalse((self.state / "box").exists())
        self.assertFalse((self.state / "image").exists())
        self.assertEqual([path.name for path in (self.project / "target").iterdir()], ["built"])

    def test_a_run_copies_the_source_and_leaves_nothing(self):
        """The container gets the source at its own path and the archive, and all is removed."""
        self.assertEqual(self.finish(self.start()), (0, ""))
        self.assertTrue((self.state / "tested").exists())
        with tarfile.open(self.state / "copied.tar") as tar:
            members = {f"/{member.name}": member for member in tar}
        self.assertIn(f"{self.project}/src/main.rs", members)
        self.assertIn("/tests.tar.zst", members)
        for left_out in ("target", "fuzz/target", ".git", ".env"):
            self.assertNotIn(f"{self.project}/{left_out}", members)
        self.assertEqual({(member.uid, member.gid) for member in members.values()}, {(1000, 1000)})
        self.assert_nothing_left()

    def test_two_runs_share_no_name(self):
        """Every run has an image and a container of its own."""
        for _ in range(2):
            self.assertEqual(self.finish(self.start())[0], 0)
        calls = [line.split() for line in (self.state / "calls").read_text().splitlines()]
        names = [call[call.index("--name") + 1] for call in calls if call[0] == "run"]
        tags = [call[call.index("-t") + 1] for call in calls if call[0] == "build"]
        self.assertEqual((len(set(names)), len(set(tags))), (2, 2))

    def test_a_source_that_cannot_be_read_whole_fails_before_any_test(self):
        """A file missing from the copy fails the run."""
        (self.state / "archiver").write_text("#!/bin/sh\n")
        status, errors = self.finish(self.start())
        self.assertEqual(status, 1)
        self.assertIn("copying the source into the container failed", errors)
        self.assertFalse((self.state / "tested").exists())
        self.assert_nothing_left()

    def test_a_stop_signal_leaves_nothing(self):
        """Each stop signal ends the run with its status, and all is removed."""
        (self.state / "hang").touch()
        for number in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            with self.subTest(number.name):
                (self.state / "tested").unlink(missing_ok=True)
                run = self.start()
                until = time.monotonic() + 30
                while not (self.state / "tested").exists() and time.monotonic() < until:
                    time.sleep(0.02)
                os.kill(run.pid, number)
                status, errors = self.finish(run)
                self.assertEqual(status, 128 + number)
                self.assertIn(f"stopped by {number.name}", errors)
                self.assert_nothing_left()

    def test_stopping_make_alone_leaves_nothing(self):
        """A stop signal to make reaches the runner, and make waits for its clean-up."""
        (self.state / "hang").touch()
        shutil.copy(ROOT / "Makefile", self.project)
        run = subprocess.Popen(["make", "test-sandbox", f"CONTAINER={self.state / 'engine'}",
                                f"SANDBOX_ARCHIVER={self.state / 'archiver'}"], cwd=self.project,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        until = time.monotonic() + 30
        while not (self.state / "tested").exists() and time.monotonic() < until:
            time.sleep(0.02)
        run.terminate()
        status = run.wait(timeout=90)
        self.assert_nothing_left()
        self.assertNotEqual(status, 0)
        self.assertIn("stopped by SIGTERM", run.communicate()[1])

    def test_a_failed_clean_up_fails_the_run_and_hides_no_test_failure(self):
        """A container that stays fails a good run, and a bad run keeps its own status."""
        self.runner.write_text(self.runner.read_text().replace("CLEAN_UP_TIME = 60.0", "CLEAN_UP_TIME = 1.0"))
        (self.state / "stuck").touch()
        status, errors = self.finish(self.start())
        self.assertEqual(status, 1)
        self.assertIn("could not remove the container", errors)
        (self.state / "status").write_text("100")
        status, errors = self.finish(self.start())
        self.assertEqual(status, 100)
        self.assertIn("the tests failed with status 100", errors)
        self.assertIn("could not remove the container", errors)


if __name__ == "__main__":
    unittest.main()
