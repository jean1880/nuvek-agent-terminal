#!/usr/bin/env python3
import argparse
import os
import secrets
import select
import shutil
import signal
import subprocess
import sys
import tarfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LABEL = "ca.nuvek.agent-terminal.sandbox-run"
ARCHIVE = "/tests.tar.zst"
HOME = "/home/sandbox-tests"
USER = 1000
MEMORY = 2 * 1024**3
PROCESSES = 256
THREADS = 8
SECONDS = 1200
RIGHTS = ("--network", "none", "--user", f"{USER}:{USER}", "--cap-drop", "ALL",
          "--security-opt", "no-new-privileges",
          "--security-opt", f"seccomp={ROOT / '.config' / 'sandbox-seccomp.json'}",
          "--security-opt", "systempaths=unconfined")
LIMITS = ("--memory", str(MEMORY), "--memory-swap", str(MEMORY), "--pids-limit", str(PROCESSES))
ENVIRONMENT = ("AGENT_TERMINAL_SANDBOX_REQUIRED=1", "LLVM_PROFILE_FILE=/dev/null", f"HOME={HOME}",
               "GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL=/dev/null")
BINARIES = "binary_id(agent-kit) + binary_id(agent-terminal::bin/agent-terminal)"
TESTS = "test(/(^|::)merge_queue::/) + test(/::queue_agent_tests::/)"
STARTER = """
limit() { cat "/sys/fs/cgroup/$1" "/sys/fs/cgroup/$2" 2>/dev/null; }
if [ "$(limit memory.max memory/memory.limit_in_bytes)" != "$1" ] || [ "$(limit pids.max pids/pids.max)" != "$2" ]; then
  echo "the container engine does not enforce the memory and process limits" >&2
  [ "$3" = wanted ] || exit 3
fi
shift 3
read -r go && exec "$@" </dev/null
"""
STOP_SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
STOP_GRACE = 20.0
CLEAN_UP_TIME = 60.0


class Failed(Exception):
    """Why a run ended before its tests did, with the status to exit with."""

    def __init__(self, why, status=1):
        """Keeps the reason and the exit status."""
        super().__init__(why)
        self.status = status


class Pipe:
    """The input of a copy into the container, which a stop signal interrupts even when nobody reads it."""

    def __init__(self, run, process):
        """Writes to the process's input."""
        self.run = run
        self.end = process.stdin.fileno()
        os.set_blocking(self.end, False)

    def write(self, data):
        """Writes one block."""
        left = memoryview(data)
        while left:
            self.run.check()
            if select.select([], [self.end], [], 0.05)[1]:
                left = left[os.write(self.end, left):]
        return len(data)


class Run:
    """One run: its image, its container and its folder, all under one name of their own."""

    def __init__(self, options):
        """Names what the run will make, without making it."""
        self.options = options
        self.name = f"agent-terminal-sandbox-{os.getpid()}-{secrets.token_hex(6)}"
        self.image = f"localhost/{self.name}"
        self.label = f"{LABEL}={self.name}"
        self.folder = ROOT / "target" / self.name
        self.box = None
        self.source = []
        self.received = []

    def check(self):
        """Stops the run when a stop signal has come."""
        if self.received:
            raise Failed(f"stopped by {signal.Signals(self.received[0]).name}", 128 + self.received[0])

    def step(self, what, command, stdin=subprocess.DEVNULL):
        """Runs one command to its end, or stops its whole group on a stop signal."""
        self.check()
        process = subprocess.Popen(command, cwd=ROOT, stdin=stdin, start_new_session=True)
        try:
            while process.poll() is None:
                self.check()
                time.sleep(0.05)
        finally:
            end_group(process)
        if process.returncode:
            raise Failed(f"{what} failed with status {process.returncode}")

    def build(self):
        """Lists the source, and builds the image and the archive of the test programs."""
        self.source = tracked_files()
        self.folder.mkdir(mode=0o700, parents=True)
        with (ROOT / ".config" / "ci.Containerfile").open("rb") as recipe:
            self.step("building the image", [
                self.options.engine, "build", "-t", self.image, "--label", self.label,
                "--build-arg", f"CI_IMAGE={self.options.image}",
                "--build-arg", f"NEXTEST_VERSION={self.options.nextest}", "-"], recipe)
        self.step("building the tests", [
            *self.options.archiver, "--locked", "--workspace", "--all-targets", "-E", BINARIES,
            "--archive-file", str(self.folder / "tests.tar.zst")])

    def start(self):
        """Starts the container, which waits for its files and ends by itself in any case."""
        self.check()
        variables = [word for variable in ENVIRONMENT for word in ("-e", variable)]
        self.box = subprocess.Popen([
            self.options.engine, "run", "--rm", "--init", "-i", "--name", self.name, "--label", self.label,
            *RIGHTS, *LIMITS, "-w", str(ROOT), *variables, self.image,
            "timeout", "--kill-after=10", str(SECONDS), "sh", "-c", STARTER, "sandbox-tests", str(MEMORY), str(PROCESSES),
            self.options.limits, "cargo-nextest", "nextest", "run", "--archive-file", ARCHIVE, "--no-fail-fast", "--hide-progress-bar",
            "--no-tests=fail", "--test-threads", str(THREADS), "-E", TESTS],
            cwd=ROOT, stdin=subprocess.PIPE, start_new_session=True)
        while self.ask("inspect", "--format", "{{.State.Running}}", self.name) != "true":
            self.check()
            if self.box.poll() is not None:
                raise Failed(f"the container did not start: status {self.box.returncode}")
            time.sleep(0.1)

    def ask(self, *arguments):
        """Returns what the engine prints for a short command, or None when it fails."""
        try:
            done = subprocess.run([self.options.engine, *arguments], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, text=True, timeout=CLEAN_UP_TIME, start_new_session=True)
        except (OSError, subprocess.TimeoutExpired):
            return None
        return None if done.returncode else done.stdout.strip()

    def copy(self):
        """Copies the source and the archive into the container, and fails when any of it cannot be read."""
        copying = subprocess.Popen([self.options.engine, "cp", "-", f"{self.name}:/"], stdin=subprocess.PIPE,
                                   start_new_session=True)
        try:
            with tarfile.open(fileobj=Pipe(self, copying), mode="w|") as tar:
                home = tarfile.TarInfo(HOME.lstrip("/"))
                home.type, home.mode = tarfile.DIRTYPE, 0o700
                tar.addfile(theirs(home))
                tar.add(self.folder / "tests.tar.zst", ARCHIVE, filter=theirs)
                add_source(tar, self.source)
            copying.stdin.close()
            while copying.poll() is None:
                self.check()
                time.sleep(0.05)
        except (OSError, tarfile.TarError) as why:
            raise Failed(f"copying the source into the container failed: {why}") from why
        finally:
            end_group(copying)
        if copying.returncode:
            raise Failed(f"copying the source into the container failed with status {copying.returncode}")

    def test(self):
        """Lets the waiting container run the tests, and returns their status."""
        try:
            self.box.stdin.write(b"go\n")
            self.box.stdin.flush()
        except OSError as why:
            raise Failed(f"the container ended before its tests: {why}") from why
        while self.box.poll() is None:
            self.check()
            time.sleep(0.05)
        if self.box.returncode == 124:
            raise Failed(f"the tests did not end within {SECONDS} seconds", 124)
        return self.box.returncode

    def clean_up(self):
        """Removes what this run made, and returns what could not be removed."""
        left = []
        if self.box:
            try:
                self.box.stdin.close()
            except OSError:
                pass
        if not self.removed(("ps", "-aq", "--filter", f"label={self.label}"), ("rm", "-f", "-v", self.name)):
            left.append(f"the container {self.name}")
        if self.box and self.box.poll() is None:
            end_group(self.box)
        if not self.removed(("images", "-q", "--filter", f"reference={self.image}"), ("image", "rm", self.image)):
            left.append(f"the image {self.image}")
        try:
            if self.folder.exists():
                shutil.rmtree(self.folder)
        except OSError as why:
            left.append(f"the folder {self.folder} ({why})")
        return left

    def removed(self, listing, removal):
        """Repeats the removal until the engine lists nothing or the time is up."""
        deadline = time.monotonic() + CLEAN_UP_TIME
        while True:
            starting = self.box is not None and self.box.poll() is None
            found = self.ask(*listing)
            if found == "" and not starting:
                return True
            if found:
                self.ask(*removal)
            if time.monotonic() > deadline:
                return False
            time.sleep(0.2)


def end_group(process):
    """Ends a command and what it started, and waits for it."""
    for number, grace in ((signal.SIGTERM, STOP_GRACE), (signal.SIGKILL, None)):
        if process.poll() is not None:
            break
        try:
            os.killpg(process.pid, number)
            process.wait(grace)
        except (ProcessLookupError, subprocess.TimeoutExpired):
            continue
    if process.stdin and not process.stdin.closed:
        try:
            process.stdin.close()
        except OSError:
            pass


def theirs(member):
    """Gives a file in the copy to the container's user."""
    member.uid = member.gid = USER
    member.uname = member.gname = ""
    return member


def tracked_files():
    """Returns the files git tracks, also in a folder that belongs to another user."""
    listed = subprocess.run(["git", "-c", f"safe.directory={ROOT}", "ls-files", "-z"], cwd=ROOT,
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
    if listed.returncode:
        raise Failed(f"git could not list the source: status {listed.returncode}")
    return sorted({ROOT / os.fsdecode(name) for name in listed.stdout.split(b"\0") if name})


def add_source(tar, files):
    """Adds the files that are not deleted, and their folders, at their own paths."""
    added = set()
    for file in files:
        try:
            file.lstat()
        except (FileNotFoundError, NotADirectoryError):
            continue
        folders = [folder for folder in file.parents if folder == ROOT or ROOT in folder.parents]
        for path in (*reversed(folders), file):
            if path not in added:
                tar.add(path, str(path), recursive=False, filter=theirs)
                added.add(path)


def parse(arguments):
    """Returns the options and the command that archives the tests."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--engine", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--nextest", required=True)
    parser.add_argument("--limits", choices=("required", "wanted"), default="required")
    parser.add_argument("archiver", nargs="+")
    options = parser.parse_args(arguments)
    if not shutil.which(options.engine):
        parser.error(f"there is no container engine at {options.engine}")
    return options


def main(arguments=None):
    """Runs the tests, cleans up, and returns non-zero when either failed."""
    run = Run(parse(arguments))
    for number in STOP_SIGNALS:
        signal.signal(number, lambda got, _frame: run.received.append(got))
    try:
        run.build()
        run.start()
        run.copy()
        status = run.test()
        problem = f"the tests failed with status {status}" if status else None
    except (Failed, OSError) as why:
        status, problem = getattr(why, "status", 1), str(why)
    finally:
        left = run.clean_up()
    if not status:
        try:
            run.check()
        except Failed as why:
            status, problem = why.status, str(why)
    if problem:
        print(f"test-sandbox: {problem}", file=sys.stderr)
    for thing in left:
        print(f"test-sandbox: could not remove {thing}", file=sys.stderr)
    return status or (1 if left else 0)


if __name__ == "__main__":
    sys.exit(main())
