#!/usr/bin/env python3
import argparse
from dataclasses import dataclass
import json
import os
from pathlib import Path
import platform
import pwd
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

import qa_env

FITS, MISMATCH, NOT_CHECKED = 0, 1, 2
VERSION = re.compile(r"\d+\.\d+\.\d+")
LOOKUP_SECONDS = 90
INSTALL_SECONDS = 300
CHECK_SECONDS = 900
LOOK_SECONDS = 10
END_SECONDS = 5
UNPRIVILEGED = "nobody"


@dataclass(frozen=True)
class Agent:
    """An agent program published on the npm registry."""

    name: str
    package: str
    pin: str


AGENTS = {
    "claude": Agent("Claude Code", "@anthropic-ai/claude-code", "tests/qa/claude/package.json"),
    "codex": Agent("Codex", "@openai/codex", "tests/qa/codex/package.json"),
}


class NotChecked(Exception):
    """A reason why a release could not be checked."""


def readable(text):
    """Returns the end of a program's output as one short line without control characters."""
    words = " ".join("".join(c if c.isprintable() else " " for c in text).split())
    return words[-400:]


def pinned_version(agent):
    """Returns the version the repository pins for an agent."""
    pins = json.loads((qa_env.ROOT / agent.pin).read_text())
    return pins["dependencies"][agent.package]


def live_members(session):
    """Returns the processes of a session that still run."""
    members = []
    for stat in Path("/proc").glob("[0-9]*/stat"):
        try:
            state, _, _, owner = stat.read_text(errors="replace").rpartition(")")[2].split()[:4]
        except (OSError, ValueError):
            continue
        if int(owner) == session and state != "Z":
            members.append(int(stat.parent.name))
    return members


def end_session(session):
    """Kills every process of a session."""
    deadline = time.monotonic() + END_SECONDS
    while (members := live_members(session)) and time.monotonic() < deadline:
        for member in members:
            try:
                os.kill(member, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        time.sleep(0.02)


def run(command, env, timeout, account=None, capture=False):
    """Runs a command in a session of its own, ends whatever it leaves, and returns its result."""
    pipe = subprocess.PIPE if capture else None
    identity = {"user": account.pw_uid, "group": account.pw_gid, "extra_groups": []} if account else {}
    with subprocess.Popen(
        command, cwd=env["HOME"], env=env, stdin=subprocess.DEVNULL, stdout=pipe, stderr=pipe,
        text=True, errors="replace", start_new_session=True, **identity,
    ) as process:
        try:
            output, errors = process.communicate(timeout=timeout)
        finally:
            end_session(process.pid)
    return subprocess.CompletedProcess(command, process.returncode, output, errors)


def unprivileged_account():
    """Returns the account that runs a release when this process is root."""
    if os.geteuid() != 0:
        return None
    try:
        return pwd.getpwnam(UNPRIVILEGED)
    except KeyError:
        raise NotChecked(f"root may not run a release, and there is no user {UNPRIVILEGED}") from None


def hand_over(folders, env, account):
    """Gives folders to an account that must not see root's home or the checkout's git data."""
    look = ["/bin/sh", "-c", '[ -r "$1" ] || [ -x "$1" ]', "sh"]
    try:
        for folder in folders:
            for path in [folder, *folder.rglob("*")]:
                os.chown(path, account.pw_uid, account.pw_gid)
        for private in [Path(pwd.getpwuid(0).pw_dir), qa_env.ROOT / ".git"]:
            if run([*look, str(private)], env, LOOK_SECONDS, account).returncode != 1:
                raise NotChecked(f"{account.pw_name} can open {private}; close it with chmod 700")
    except (OSError, subprocess.SubprocessError) as error:
        raise NotChecked(f"root cannot hand the release to {account.pw_name}: {error}") from None


def npm(arguments, env, timeout, account):
    """Runs npm in an empty home and returns its output."""
    try:
        result = run(["npm", *arguments], env, timeout, account, capture=True)
    except subprocess.TimeoutExpired:
        raise NotChecked(f"npm gave no answer in {timeout} s") from None
    except OSError as error:
        raise NotChecked(f"npm did not start: {error.strerror}") from None
    if result.returncode:
        raise NotChecked(f"npm failed: {readable(result.stderr)}")
    return result.stdout


def latest_version(agent, env, account):
    """Asks the registry for an agent's latest version."""
    try:
        answer = npm(["view", f"{agent.package}@latest", "version", "--json"], env, LOOKUP_SECONDS, account)
    except NotChecked as error:
        raise NotChecked(f"the version source cannot be reached: {error}") from None
    try:
        version = json.loads(answer)
    except ValueError:
        version = None
    if not isinstance(version, str) or not VERSION.fullmatch(version):
        raise NotChecked(f"the version source names no version: {readable(answer)}")
    return version


def musl():
    """Returns whether this system uses the musl C library."""
    return any(Path("/lib").glob("ld-musl-*"))


def program_path(key, modules):
    """Returns where an installed agent's program is."""
    if key == "codex":
        return modules / ".bin/codex"
    machine = {"x86_64": "x64", "aarch64": "arm64"}.get(platform.machine(), platform.machine())
    libc = "-musl" if musl() else ""
    return modules / f"@anthropic-ai/claude-code-linux-{machine}{libc}/claude"


def install(key, version, folder, env, account):
    """Installs one release in a folder, running none of its scripts, and returns its program."""
    package = AGENTS[key].package
    npm(
        ["install", "--prefix", str(folder), "--ignore-scripts", "--no-audit", "--no-fund",
         "--no-save", f"{package}@{version}"],
        env, INSTALL_SECONDS, account,
    )
    program = program_path(key, folder / "node_modules")
    if not program.is_file():
        raise NotChecked(f"the package has no {program.relative_to(folder)}")
    return program


def build_checker():
    """Builds the program that compares a release with the app's adapters."""
    subprocess.run(
        ["cargo", "build", "--locked", "-p", "agent-kit", "--example", "agent_fit"],
        cwd=qa_env.ROOT, check=True,
    )
    target = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    return qa_env.ROOT / target / "debug/examples/agent_fit"


def compare(checker, key, program, version, env, account):
    """Runs the checker and returns its exit status."""
    command = [str(checker), key, str(program), version]
    try:
        status = run(command, env, CHECK_SECONDS, account).returncode
    except subprocess.TimeoutExpired:
        raise NotChecked(f"the check did not end in {CHECK_SECONDS} s") from None
    except OSError as error:
        raise NotChecked(f"the checker did not start: {error.strerror}") from None
    if status not in (FITS, MISMATCH, NOT_CHECKED):
        raise NotChecked(f"the check ended with status {status}")
    return status


def check(key, version, checker):
    """Checks one agent's release and returns the exit status."""
    agent = AGENTS[key]
    label = agent.name
    try:
        pinned = pinned_version(agent)
        with tempfile.TemporaryDirectory(prefix="agent-release-") as temporary:
            root = Path(temporary)
            home = root / "home"
            home.mkdir(mode=0o700)
            folder = root / "release"
            folder.mkdir()
            env = qa_env.isolated_env(home)
            account = unprivileged_account()
            if account:
                checker = shutil.copy(checker, root / "checker")
                root.chmod(0o711)
                hand_over([home, folder], env, account)
            version = version or latest_version(agent, env, account)
            label = f"{agent.name} {version}"
            news = "the pinned version" if version == pinned else f"new, {pinned} is pinned"
            print(f"{label}: {news}", flush=True)
            program = install(key, version, folder, env, account)
            status = compare(checker, key, program, version, env, account)
    except NotChecked as error:
        print(f"RESULT {label}: NOT CHECKED, {error}")
        return NOT_CHECKED
    result = {FITS: "fits the app", MISMATCH: "DOES NOT FIT the app, see MISMATCH above",
              NOT_CHECKED: "NOT CHECKED in full, see above"}[status]
    print(f"RESULT {label}: {result}")
    return status


def main():
    parser = argparse.ArgumentParser(
        description="Checks an agent's latest release against the app's adapters; no account, no model call.",
        epilog="Exit status: 0 it fits, 1 it does not, 2 it could not be checked.",
    )
    parser.add_argument("agent", choices=sorted(AGENTS))
    parser.add_argument("--version", help="check this version instead of the latest")
    args = parser.parse_args()
    if args.version and not VERSION.fullmatch(args.version):
        parser.error("a version has the form 1.2.3")
    try:
        checker = build_checker()
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"RESULT {AGENTS[args.agent].name}: NOT CHECKED, the checker does not build: {error}")
        return NOT_CHECKED
    return check(args.agent, args.version, checker)


if __name__ == "__main__":
    sys.exit(main())
