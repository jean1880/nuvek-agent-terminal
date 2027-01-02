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
LARGE = 4_000_000
ENGINE = """#!/bin/sh
state=$(dirname "$0")
echo "$*" >> "$state/calls"
[ "$1" != run ] || trap '' TERM
name=$(echo "$*" | grep -o 'agent-terminal-sandbox-[0-9]*-[0-9a-f]*' | head -n 1)
box="$state/box-$name"
image="$state/image-$name"
hold() {
  if [ -e "$state/hold-$1" ]; then touch "$state/held-$1"; fi
  while [ -e "$state/hold-$1" ]; do sleep 0.05; done
}
[ "$1" = cp ] || hold "$1"
case "$1" in
build) cat > /dev/null; touch "$image" ;;
run)
  touch "$box"
  if read -r go; then touch "$state/tested-$name"; fi
  while [ -e "$state/hang" ] && [ -e "$box" ]; do sleep 0.05; done
  [ -e "$state/stuck" ] || rm -f "$box"
  exit "$(cat "$state/status")" ;;
inspect) [ -e "$box" ] && echo true ;;
cp) head -c 1000000 > "$state/copied-$name"; hold cp; cat >> "$state/copied-$name" ;;
ps) if [ -e "$box" ]; then echo box; fi; touch "$state/asked-ps" ;;
rm) [ -e "$state/stuck" ] || rm -f "$box" ;;
images) if [ -e "$image" ]; then echo image; fi ;;
image) rm -f "$image" ;;
esac
"""
ARCHIVER = """#!/bin/sh
for last; do :; done
echo archive > "$last"
"""


class SandboxProfile(unittest.TestCase):
    """The rights that the runner asks for, as they are written down."""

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

    def test_the_listed_rights_and_limits_are_these(self):
        """The runner's lists of rights and limits hold these only, and no workflow names a privileged container."""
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


class SandboxLimits(unittest.TestCase):
    """What the container does before the tests when its limits are not in force."""

    def begin(self, limits):
        """Runs the container's first script here, where no such limits exist, and returns what came of it."""
        return subprocess.run(["sh", "-c", sandbox_tests.STARTER, "sandbox-tests", "1", "1", limits, "echo", "tested"],
                              input="go\n", capture_output=True, text=True, timeout=30)

    def test_required_limits_stop_the_run(self):
        """Without the limits nothing runs, and the reason is given."""
        done = self.begin("required")
        self.assertEqual((done.returncode, done.stdout), (3, ""))
        self.assertIn("does not enforce", done.stderr)

    def test_wanted_limits_only_give_notice(self):
        """Without the limits the tests still run, and the log says so."""
        done = self.begin("wanted")
        self.assertEqual((done.returncode, done.stdout), (0, "tested\n"))
        self.assertIn("does not enforce", done.stderr)

    def test_limits_are_required_unless_the_caller_says_otherwise(self):
        """The default is the strict one."""
        self.assertEqual(sandbox_tests.parse(["--engine", "sh", "--image", "base", "--nextest", "1", "true"]).limits,
                         "required")


class SandboxRun(unittest.TestCase):
    """The runner's own steps, with shell scripts standing in for the container engine and cargo."""

    def setUp(self):
        """Makes a small git project, in a folder whose name needs quoting, and the stand-ins."""
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.state = Path(scratch.name) / "state"
        self.state.mkdir()
        self.project = Path(scratch.name).resolve() / "it's $(a) folder"
        for name in ("tools", ".config", "src", "target"):
            (self.project / name).mkdir(parents=True)
        self.runner = self.project / "tools" / "sandbox_tests.py"
        shutil.copy(ROOT / "tools" / "sandbox_tests.py", self.runner)
        for name in (".config/ci.Containerfile", "src/main.rs", "src/deleted.rs"):
            (self.project / name).write_text(name)
        (self.project / "src" / "large").write_bytes(bytes(LARGE))
        (self.project / ".gitignore").write_text("target\n.env*\n")
        self.git("init", "-q")
        self.git("add", ".")
        self.tracked = set(self.git("ls-files").splitlines())
        for name in ("target/built", ".env", "src/.env.local", "src/untracked.rs"):
            (self.project / name).write_text(name)
        for name, script in (("engine", ENGINE), ("archiver", ARCHIVER)):
            (self.state / name).write_text(script)
            (self.state / name).chmod(0o755)
        (self.state / "status").write_text("0")

    def git(self, *arguments):
        """Runs git in the project and returns what it prints."""
        return subprocess.run(["git", *arguments], cwd=self.project, check=True, stdout=subprocess.PIPE, text=True).stdout

    def start(self, **variables):
        """Starts the runner."""
        return subprocess.Popen([
            sys.executable, "-B", str(self.runner), "--engine", str(self.state / "engine"), "--image", "base", "--nextest", "1",
            "--", str(self.state / "archiver")], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            env={**os.environ, **variables})

    def finish(self, run):
        """Waits for the runner and returns its status and its errors."""
        _, errors = run.communicate(timeout=90)
        return run.returncode, errors

    def wait_for(self, pattern, count=1):
        """Waits until the stand-ins have made this many files of a name."""
        until = time.monotonic() + 30
        while len(list(self.state.glob(pattern))) < count:
            self.assertLess(time.monotonic(), until, f"no {pattern}")
            time.sleep(0.02)

    def calls(self, command):
        """Returns what the runner asked the engine with one command."""
        lines = (self.state / "calls").read_text().splitlines()
        return [line.split() for line in lines if line.split()[0] == command]

    def assert_nothing_left(self):
        """Checks that the containers, the images and the folders are gone."""
        self.assertEqual([*self.state.glob("box-*"), *self.state.glob("image-*")], [])
        self.assertEqual([path.name for path in (self.project / "target").iterdir()], ["built"])

    def test_a_run_copies_what_git_tracks_and_leaves_nothing(self):
        """The copy holds the tracked files that exist, their folders and the archive, and the run removes its own."""
        (self.project / "src" / "deleted.rs").unlink()
        self.assertEqual(self.finish(self.start()), (0, ""))
        with tarfile.open(next(self.state.glob("copied-*"))) as tar:
            members = {f"/{member.name}": member for member in tar}
        files = {name for name, member in members.items() if member.isfile()}
        expected = {f"{self.project}/{name}" for name in self.tracked - {"src/deleted.rs"}}
        self.assertEqual(files, expected | {"/tests.tar.zst"})
        self.assertIn(f"{self.project}/src", members)
        self.assertEqual({(member.uid, member.gid) for member in members.values()}, {(1000, 1000)})
        self.assertIn(" --no-tests=fail ", (self.state / "calls").read_text())
        tag = self.calls("build")[0][2]
        self.assertEqual(self.calls("image"), [["image", "rm", tag]])
        self.assert_nothing_left()

    def test_it_lists_the_source_in_a_folder_of_another_user(self):
        """The runner works where git refuses the folder because of its owner."""
        other = {"GIT_TEST_ASSUME_DIFFERENT_OWNER": "1"}
        refused = subprocess.run(["git", "ls-files"], cwd=self.project, env={**os.environ, **other}, capture_output=True)
        self.assertNotEqual(refused.returncode, 0)
        self.assertEqual(self.finish(self.start(**other)), (0, ""))

    def test_two_runs_at_once_remove_only_their_own(self):
        """A run that is stopped leaves the container, the image and the folder of another one alone."""
        (self.state / "hang").touch()
        stopped, other = self.start(), self.start()
        self.wait_for("tested-*", 2)
        stopped.terminate()
        self.assertEqual(self.finish(stopped)[0], 128 + signal.SIGTERM)
        for pattern in ("box-*", "image-*"):
            self.assertEqual([f"-{other.pid}-" in path.name for path in self.state.glob(pattern)], [True])
        self.assertEqual(len(list((self.project / "target").glob(f"*-{other.pid}-*"))), 1)
        (self.state / "hang").unlink()
        self.assertEqual(self.finish(other), (0, ""))
        self.assert_nothing_left()

    def test_a_missing_archive_fails_before_any_test(self):
        """A run whose archive was not made fails at the copy."""
        (self.state / "archiver").write_text("#!/bin/sh\n")
        self.assert_the_copy_fails(self.start())

    def test_a_source_file_that_cannot_be_read_whole_fails_before_any_test(self):
        """A file that ends early while it is copied fails the run."""
        (self.state / "hold-cp").touch()
        run = self.start()
        self.wait_for("held-cp")
        os.truncate(self.project / "src" / "large", 0)
        (self.state / "hold-cp").unlink()
        self.assertIn("unexpected end of data", self.assert_the_copy_fails(run))

    def assert_the_copy_fails(self, run):
        """Checks that a run ends at the copy, without a test and with nothing left, and returns its errors."""
        status, errors = self.finish(run)
        self.assertEqual(status, 1)
        self.assertIn("copying the source into the container failed", errors)
        self.assertEqual(list(self.state.glob("tested-*")), [])
        self.assert_nothing_left()
        return errors

    def assert_stopped(self, run, number=signal.SIGTERM):
        """Checks that a run ended by a stop signal, with its status and with nothing left."""
        status, errors = self.finish(run)
        self.assertEqual(status, 128 + number)
        self.assertIn(f"stopped by {number.name}", errors)
        self.assert_nothing_left()

    def test_a_stop_signal_during_the_tests_leaves_nothing(self):
        """Each stop signal ends a run whose tests hang."""
        (self.state / "hang").touch()
        for count, number in enumerate((signal.SIGTERM, signal.SIGINT, signal.SIGHUP), 1):
            with self.subTest(number.name):
                run = self.start()
                self.wait_for("tested-*", count)
                run.send_signal(number)
                self.assert_stopped(run, number)

    def test_a_stop_before_the_container_exists_removes_it_once_made(self):
        """A container that the engine makes only after the clean-up has begun is removed too."""
        (self.state / "hang").touch()
        (self.state / "hold-run").touch()
        run = self.start()
        self.wait_for("held-run")
        run.terminate()
        self.wait_for("asked-ps")
        self.assertEqual(list(self.state.glob("box-*")), [])
        (self.state / "hold-run").unlink()
        self.assert_stopped(run)
        self.assertEqual(list(self.state.glob("tested-*")), [])

    def test_a_stop_while_the_engine_does_not_read_the_copy_leaves_nothing(self):
        """A stop signal ends a copy that waits for the engine to read on."""
        (self.state / "hold-cp").touch()
        run = self.start()
        self.wait_for("held-cp")
        time.sleep(0.5)
        run.terminate()
        self.assert_stopped(run)

    def test_a_stop_during_the_clean_up_finishes_it_and_fails_the_run(self):
        """A good run that is stopped while it removes its image still removes all, and is not good."""
        (self.state / "hold-image").touch()
        run = self.start()
        self.wait_for("held-image")
        run.terminate()
        (self.state / "hold-image").unlink()
        self.assert_stopped(run)

    def test_stopping_make_alone_leaves_nothing(self):
        """A TERM to make reaches the runner, and make waits for its clean-up."""
        (self.state / "hang").touch()
        shutil.copy(ROOT / "Makefile", self.project)
        run = subprocess.Popen(["make", "test-sandbox", f"CONTAINER={self.state / 'engine'}",
                                f"SANDBOX_ARCHIVER={self.state / 'archiver'}"], cwd=self.project,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.wait_for("tested-*")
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
