#!/usr/bin/env python3
import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

WRAPPER = ("xvfb-run", "-a", "-f", "{runtime}/Xauthority", "dbus-run-session", "--")
STOP_SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
STOP_GRACE = 20.0
ANSI = re.compile(r"\x1b\[[0-9;]*m")
FAILED_TEST = re.compile(r"^\s*(?:FAIL|TIMEOUT|ABORT|SIG[A-Z]+)\s+\[[^\]]*\]\s+(?:\([^)]*\)\s+)?(\S+ \S+)\s*$", re.M)
RAN = re.compile(r"Summary \[[^\]]*\]\s+(\d+)(?:/\d+)? tests? run")
RUN_ONLY_SWITCHES = {"--no-fail-fast", "--fail-fast", "--ff", "--nff", "--no-capture", "--nocapture", "--hide-progress-bar"}
RUN_ONLY_OPTIONS = {"-j", "--jobs", "--test-threads", "--no-tests", "--max-fail", "--retries", "--flaky-result",
                    "--failure-output", "--success-output", "--status-level", "--final-status-level", "--show-progress"}


def list_command(command):
    """Returns the command that lists the tests a run command selects."""
    start = command.index("run", command.index("nextest"))
    kept = [*command[:start], "list"]
    words = iter(command[start + 1:])
    for word in words:
        name = word.split("=", 1)[0]
        if name in RUN_ONLY_OPTIONS:
            if "=" not in word:
                next(words, None)
        elif name not in RUN_ONLY_SWITCHES and not re.fullmatch(r"-j\d+", word):
            kept.append(word)
    return [*kept, "--message-format", "json"]


def selected_tests(command):
    """Returns how many tests nextest selects for a run command, or None when it cannot say."""
    listing = subprocess.run(list_command(command), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True)
    if listing.returncode:
        return None
    suites = json.loads(listing.stdout)["rust-suites"].values()
    return sum(case["filter-match"]["status"] == "matches" for suite in suites for case in suite["testcases"].values())


def default_parts():
    """Returns half the usable CPUs, from one to eight."""
    return min(max(len(os.sched_getaffinity(0)) // 2, 1), 8)


class Part:
    """One share of the run, with its own process group, display, bus and XDG folders."""

    def __init__(self, number, count, options):
        """Starts the part's command, writing its output to the part's log."""
        self.name = f"part {number}/{count}"
        home = options.home / f"part-{number}"
        self.runtime = Path(tempfile.mkdtemp(prefix="at-display-"))
        env = dict(os.environ, XDG_RUNTIME_DIR=str(self.runtime))
        for kind in ("config", "data", "state", "cache"):
            directory = home / kind
            directory.mkdir(mode=0o700, parents=True, exist_ok=True)
            env[f"XDG_{kind.upper()}_HOME"] = str(directory)
        wrapper = [word.format(runtime=self.runtime) for word in options.wrapper]
        command = [*wrapper, *options.command, *part_config(number, options), "--partition", f"count:{number}/{count}"]
        self.log = options.logs / f"part-{number}.log"
        self.started = time.monotonic()
        with self.log.open("wb") as output:
            self.process = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT, start_new_session=True)

    def text(self):
        """Returns the part's output so far, without colour codes."""
        return ANSI.sub("", self.log.read_text(encoding="utf-8", errors="replace"))

    def signal_group(self, number):
        """Sends a signal to the part's process group and returns whether any of it is left."""
        try:
            os.killpg(self.process.pid, number)
        except ProcessLookupError:
            return False
        return True


def part_config(number, options):
    """Returns the arguments that give a part a JUnit file of its own."""
    if not options.config.is_file():
        return []
    text = options.config.read_text(encoding="utf-8")
    path = options.logs / f"part-{number}.toml"
    path.write_text(text.replace('path = "junit.xml"', f'path = "junit-{options.name}-{number}.xml"'), encoding="utf-8")
    return ["--config-file", str(path)]


def stop(parts):
    """Ends every process left in the parts' groups and removes their runtime directories."""
    left = [part for part in parts if part.signal_group(signal.SIGTERM)]
    deadline = time.monotonic() + STOP_GRACE
    while left and time.monotonic() < deadline:
        time.sleep(0.05)
        for part in left:
            part.process.poll()
        left = [part for part in left if part.signal_group(0)]
    for part in left:
        part.signal_group(signal.SIGKILL)
    for part in parts:
        part.process.wait()
        shutil.rmtree(part.runtime, ignore_errors=True)


def report(part):
    """Prints a finished part's result, with its whole output when it failed."""
    code = part.process.returncode
    text = part.text()
    seconds = time.monotonic() - part.started
    if code:
        print(f"---- {part.name} output ----\n{text}---- end of {part.name} ----")
    ran = RAN.findall(text)
    result = f"FAILED with status {code}" if code else "passed"
    print(f"{part.name} {result} in {seconds:.0f} s, {ran[-1] if ran else 0} tests run ({part.log})", flush=True)


def parse(arguments):
    """Returns the options and the command each part runs."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--parts", type=int, default=0)
    parser.add_argument("--expect", type=int)
    parser.add_argument("--name", default="display")
    parser.add_argument("--home", type=Path, required=True)
    parser.add_argument("--logs", type=Path, required=True)
    parser.add_argument("--config", type=Path, default=Path(".config/nextest.toml"))
    parser.add_argument("--wrapper", type=str.split, default=list(WRAPPER))
    parser.add_argument("command", nargs="+")
    options = parser.parse_args(arguments)
    if options.parts < 0:
        parser.error("--parts cannot be negative")
    return options


def main(arguments=None):
    """Runs the command in parallel parts and returns non-zero when any part fails."""
    options = parse(arguments)
    count = options.parts or default_parts()
    options.logs.mkdir(parents=True, exist_ok=True)
    received = []
    for number in STOP_SIGNALS:
        signal.signal(number, lambda got, _frame: received.append(got))
    parts = []
    selected = selected_tests(options.command)
    if received:
        return 128 + received[0]
    if selected is None:
        print("nextest could not list the selected tests", file=sys.stderr)
        return 1
    if options.expect not in (None, selected):
        print(f"expected {options.expect} tests, but nextest selects {selected}", file=sys.stderr)
        return 1
    print(f"running {selected} tests in {count} parts, each with its own display, D-Bus session and XDG folders", flush=True)
    try:
        for number in range(1, count + 1):
            if received:
                break
            parts.append(Part(number, count, options))
        running = list(parts)
        while running and not received:
            time.sleep(0.1)
            for part in [part for part in running if part.process.poll() is not None]:
                running.remove(part)
                report(part)
    finally:
        stop(parts)
    if received:
        print(f"interrupted: every part was stopped; their output is in {options.logs}", file=sys.stderr)
        return 128 + received[0]
    ran = sum(int(found) for part in parts for found in RAN.findall(part.text())[-1:])
    print(f"nextest selected {selected} tests; the parts ran {ran}", flush=True)
    failed = [part for part in parts if part.process.returncode]
    for part in failed:
        print(f"FAILED {part.name} (status {part.process.returncode}, {part.log})", file=sys.stderr)
        for test in sorted(set(FAILED_TEST.findall(part.text()))):
            print(f"    {test}", file=sys.stderr)
    if failed:
        return 1
    if not selected or ran != selected:
        print("the parts did not run exactly the selected tests", file=sys.stderr)
        return 1
    print(f"all {count} parts passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
