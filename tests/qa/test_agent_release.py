#!/usr/bin/env python3
import contextlib
import io
import os
from pathlib import Path
import pwd
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import agent_release

NPM = """#!/bin/sh
echo "$@" >> "{log}"
env | grep -c TOKEN >> "{log}"
case "$1" in
view) {view} ;;
install)
  bin="$3/node_modules/.bin"
  mkdir -p "$bin"
  {install} ;;
esac
"""


class AgentReleaseTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.log = self.root / "npm.log"
        user = patch.object(agent_release.os, "geteuid", return_value=1000)
        user.start()
        self.addCleanup(user.stop)

    def script(self, name, body):
        path = self.root / name
        path.write_text(body)
        path.chmod(0o755)
        return path

    def run_check(self, view="echo '\"9.9.9\"'", install='echo x > "$bin/codex"', checker="exit 0", version=None):
        self.script("npm", NPM.format(log=self.log, view=view, install=install))
        checker = self.script("checker", f"#!/bin/sh\n{checker}\n")
        output = io.StringIO()
        environment = {"PATH": f"{self.root}:{os.environ['PATH']}", "SYNTHETIC_TOKEN": "synthetic-value"}
        with patch.dict(os.environ, environment), contextlib.redirect_stdout(output):
            status = agent_release.check("codex", version, checker)
        return status, output.getvalue()

    def test_a_new_release_is_installed_without_its_scripts_and_a_pass_names_it(self):
        status, output = self.run_check()
        self.assertEqual(status, agent_release.FITS)
        pinned = agent_release.pinned_version(agent_release.AGENTS["codex"])
        self.assertIn(f"Codex 9.9.9: new, {pinned} is pinned", output)
        self.assertIn("RESULT Codex 9.9.9: fits the app", output)
        view, view_tokens, install, install_tokens = self.log.read_text().splitlines()
        self.assertEqual(view, "view @openai/codex@latest version --json")
        self.assertIn("--ignore-scripts", install)
        self.assertTrue(install.endswith("@openai/codex@9.9.9"))
        self.assertEqual((view_tokens, install_tokens), ("0", "0"))
        folder = Path(install.split()[2])
        self.assertTrue(folder.is_relative_to(tempfile.gettempdir()))
        self.assertFalse(folder.exists())

    def test_an_unreachable_or_odd_version_source_is_reported_and_never_a_pass(self):
        for view, reason in [
            ("echo 'getaddrinfo ENOTFOUND' >&2; exit 1", "cannot be reached: npm failed: getaddrinfo ENOTFOUND"),
            ("true", "names no version"),
            ("echo '[\"1.0.0\"]'", "names no version"),
            ("echo '\"1.0.0; rm\"'", "names no version"),
        ]:
            with self.subTest(view=view):
                self.log.unlink(missing_ok=True)
                status, output = self.run_check(view=view)
                self.assertEqual(status, agent_release.NOT_CHECKED)
                self.assertIn("RESULT Codex: NOT CHECKED, the version source", output)
                self.assertIn(reason, output)
                self.assertNotIn("fits", output)
                self.assertNotIn("install", self.log.read_text())

    def test_a_missing_npm_is_reported(self):
        with tempfile.TemporaryDirectory() as empty, patch.dict(os.environ, {"PATH": empty}), \
                contextlib.redirect_stdout(io.StringIO()) as output:
            status = agent_release.check("codex", None, Path("/nonexistent"))
        self.assertEqual(status, agent_release.NOT_CHECKED)
        self.assertIn("npm did not start", output.getvalue())

    def test_a_failed_or_incomplete_install_is_not_a_pass(self):
        for install, reason in [("exit 1", "npm failed"), ("true", "the package has no node_modules/.bin/codex")]:
            with self.subTest(install=install):
                status, output = self.run_check(install=install)
                self.assertEqual(status, agent_release.NOT_CHECKED)
                self.assertIn(f"RESULT Codex 9.9.9: NOT CHECKED, {reason}", output)

    def test_the_checkers_verdict_is_the_result(self):
        for code, status, words in [
            (1, agent_release.MISMATCH, "DOES NOT FIT"),
            (2, agent_release.NOT_CHECKED, "NOT CHECKED in full"),
            (101, agent_release.NOT_CHECKED, "ended with status 101"),
        ]:
            with self.subTest(code=code):
                got, output = self.run_check(checker=f"exit {code}")
                self.assertEqual(got, status)
                self.assertIn(words, output)

    def test_a_named_version_is_checked_without_asking_for_the_latest(self):
        status, output = self.run_check(view="exit 1", version="1.2.3")
        self.assertEqual(status, agent_release.FITS)
        self.assertIn("RESULT Codex 1.2.3: fits", output)

    def test_every_agent_has_a_pinned_version(self):
        for agent in agent_release.AGENTS.values():
            self.assertRegex(agent_release.pinned_version(agent), r"^\d+\.\d+\.\d+$")

    def test_a_programs_words_cannot_start_a_log_command(self):
        self.assertEqual(agent_release.readable("a\n::error::b\x1b[0m\r"), "a ::error::b [0m")

    def runs(self, pid):
        try:
            return Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()[0] != "Z"
        except OSError:
            return False

    def test_a_timeout_ends_what_a_command_started(self):
        pid = self.root / "pid"
        start = f"sleep 300 & echo $! > '{pid}'; wait"
        for limit, steps, reason in [
            ("LOOKUP_SECONDS", {"view": start}, "npm gave no answer in 1 s"),
            ("INSTALL_SECONDS", {"install": start}, "npm gave no answer in 1 s"),
            ("CHECK_SECONDS", {"checker": start}, "the check did not end in 1 s"),
            ("CHECK_SECONDS", {"checker": f"set -m; {start}"}, "the check did not end in 1 s"),
        ]:
            with self.subTest(steps=steps), patch.object(agent_release, limit, 1):
                pid.unlink(missing_ok=True)
                status, output = self.run_check(**steps)
                self.assertEqual(status, agent_release.NOT_CHECKED)
                self.assertIn(reason, output)
                self.assertFalse(self.runs(pid.read_text().strip()))

    def test_a_command_that_ends_leaves_nothing_running(self):
        pid = self.root / "pid"
        status, _ = self.run_check(checker=f"sleep 300 & echo $! > '{pid}'")
        self.assertEqual(status, agent_release.FITS)
        self.assertFalse(self.runs(pid.read_text().strip()))

    def run_as_root(self, look):
        account = pwd.getpwuid(os.getuid())
        used = []
        real = agent_release.run

        def recorded(command, env, timeout, account=None, capture=False):
            used.append((Path(command[0]).name, account))
            if command[0] == "/bin/sh":
                return subprocess.CompletedProcess(command, look)
            return real(command, env, timeout, capture=capture)

        with patch.object(agent_release.os, "geteuid", return_value=0), \
                patch.object(agent_release.pwd, "getpwnam", return_value=account), \
                patch.object(agent_release, "run", side_effect=recorded):
            status, output = self.run_check()
        return status, output, used, account

    def test_root_hands_every_step_to_an_unprivileged_account(self):
        status, _, used, account = self.run_as_root(look=1)
        self.assertEqual(status, agent_release.FITS)
        self.assertEqual(used, [(name, account) for name in ["sh", "sh", "npm", "npm", "checker"]])

    def test_root_runs_no_release_unless_its_private_files_are_closed(self):
        for look in [0, 2]:
            with self.subTest(look=look):
                status, output, used, _ = self.run_as_root(look)
                self.assertEqual(status, agent_release.NOT_CHECKED)
                self.assertIn("close it with chmod 700", output)
                self.assertEqual(len(used), 1)

    def test_root_without_an_unprivileged_account_checks_nothing(self):
        with patch.object(agent_release.os, "geteuid", return_value=0), \
                patch.object(agent_release.pwd, "getpwnam", side_effect=KeyError):
            status, output = self.run_check()
        self.assertEqual(status, agent_release.NOT_CHECKED)
        self.assertIn("there is no user nobody", output)
        self.assertFalse(self.log.exists())


if __name__ == "__main__":
    unittest.main()
