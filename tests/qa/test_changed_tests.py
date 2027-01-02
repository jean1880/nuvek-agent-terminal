import json
import re
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / "tools" / "changed_tests.py"
sys.path.insert(0, str(TOOL.parent))

import changed_tests  # noqa: E402

TESTS = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn works() {}\n}\n"
FILES = {
    "Cargo.toml": '[package]\nname = "agent-terminal"\nversion = "1.0.0"\n[dependencies]\nserde = "1"\n',
    "Cargo.lock": '[[package]]\nname = "agent-terminal"\nversion = "1.0.0"\n'
                  '[[package]]\nname = "serde"\nversion = "1.0.0"\nsource = "registry"\n',
    "build.rs": "fn main() {}\n",
    "Makefile": "all:\n",
    "README.md": "text\n",
    "rust-toolchain.toml": '[toolchain]\nchannel = "stable"\n',
    "src/main.rs": "mod chat;\nmod icons;\nmod lonely;\n#[cfg(test)]\nmod testutil;\nuse agent_kit::{diff, git};\n",
    "src/icons.rs": TESTS,
    "src/lonely.rs": "fn nothing() {}\n",
    "src/testutil.rs": "pub mod seeds;\n",
    "src/testutil/seeds.rs": "pub fn seed() {}\n",
    "src/chat/mod.rs": "pub mod view;\n",
    "src/chat/view.rs": 'mod cards;\nmod transcript;\nconst STYLE: &str = include_str!("view/style.css");\n'
                        "#[cfg(test)]\nmod gap_tests;\n" + TESTS,
    "src/chat/view/style.css": "a {}\n",
    "src/chat/view/cards.rs": "use agent_core::{\n    event::{Event, Kind},\n    adapter,\n};\n" + TESTS,
    "src/chat/view/transcript.rs": "use crate::git;\nfn draw() {}\n",
    "src/chat/view/gap_tests.rs": "use super::tests::fake;\nuse crate::testutil::seeds;\n#[test]\nfn gaps() {}\n",
    "src/chat/view/tests/fake.rs": "pub fn fake() {}\n",
    "tests/icons.rs": "#[test]\nfn bundled() {}\n",
    "tests/fixtures/real/turn.jsonl": "{}\n",
    "tests/fixtures/real/unused.jsonl": "{}\n",
    "assets/icons/a.svg": "<svg/>\n",
    "crates/agent-core/Cargo.toml": '[package]\nname = "agent-core"\nversion = "1.0.0"\n',
    "crates/agent-core/src/lib.rs": "pub mod adapter;\npub mod event;\n",
    "crates/agent-core/src/event.rs": TESTS,
    "crates/agent-core/src/adapter.rs": 'const TURN: &str = include_str!("../../../tests/fixtures/real/turn.jsonl");\n' + TESTS,
    "crates/agent-kit/src/lib.rs": "pub mod git;\npub mod diff;\n",
    "crates/agent-kit/src/git.rs": "use agent_core::event::Event;\n" + TESTS,
    "crates/agent-kit/src/diff.rs": TESTS,
}


class Repository(unittest.TestCase):
    """A small repository shaped like this one."""

    def setUp(self):
        """Commits the repository's files."""
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.scratch = Path(scratch.name)
        self.root = self.scratch / "repo"
        for path, text in FILES.items():
            self.put(path, text)
        self.git("init", "-q", "-b", "master")
        self.commit()

    def git(self, *arguments):
        """Runs git in the repository."""
        subprocess.run(["git", "-C", str(self.root), "-c", "user.name=t", "-c", "user.email=t@example.com",
                        "-c", "core.hooksPath=/dev/null", *arguments], check=True)

    def commit(self):
        """Commits everything."""
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "state")

    def put(self, path, text):
        """Writes one file."""
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text)

    def selected(self, *paths):
        """Returns the filters chosen when some files get a line more."""
        for path in paths:
            with (self.root / path).open("a") as file:
                file.write("\n")
        return self.selection()

    def selection(self):
        """Returns the filters chosen for the repository's uncommitted changes."""
        start, changed = changed_tests.changed_files(self.root, "HEAD")
        found = changed_tests.select(self.root, changed, changed_tests.old_text(self.root, start))
        self.noted = {path for path, _ in found.notes}
        self.needs_tests = found.needs_tests
        return {pick.expression() for _, _, pick in found.picks}


def window(*modules):
    """Returns the filter for some modules of the window."""
    return f"(package(=agent-terminal) & kind(bin) & test(/^({'|'.join(modules)})::/))"


def using(package, *modules):
    """Returns the filter for the modules of a package that use something."""
    return f"(package(={package}) & test(/^({'|'.join(modules)})::/))"


CORE, KIT, WHOLE_WINDOW = ("(package(=agent-core))", "(package(=agent-kit))", "(package(=agent-terminal))")


class Rules(Repository):
    """Which tests each kind of change selects."""

    def test_a_source_file_selects_its_module_and_its_parents_tests(self):
        """The parent's own test modules run, not its other children."""
        self.assertEqual(self.selected("src/chat/view/transcript.rs"),
                         {window("chat::view::transcript"), window("chat::view::gap_tests", "chat::view::tests")})

    def test_a_file_without_tests_anywhere_above_selects_its_users(self):
        """Its tests are then those of the modules that call it."""
        self.put("src/chat/quiet.rs", "pub fn hush() {}\n")
        self.put("src/icons.rs", "use crate::chat::quiet;\n" + TESTS)
        self.assertIn(window("icons::tests"), self.selection())

    def test_a_deleted_file_selects_its_parents_tests(self):
        """A file that is gone is still a change."""
        (self.root / "src/chat/view/transcript.rs").unlink()
        self.assertIn(window("chat::view::gap_tests", "chat::view::tests"), self.selection())

    def test_a_new_file_git_does_not_track_is_a_change(self):
        """Work not committed yet counts."""
        self.put("src/chat/view/fresh.rs", TESTS)
        self.assertIn(window("chat::view::fresh"), self.selection())

    def test_a_changed_test_selects_itself(self):
        """Nothing else runs for it."""
        self.assertEqual(self.selected("src/chat/view/gap_tests.rs"), {window("chat::view::gap_tests")})

    def test_a_test_helper_selects_the_tests_that_use_it(self):
        """A helper holds no test, so its users stand for it."""
        self.assertEqual(self.selected("src/chat/view/tests/fake.rs"), {window("chat::view::tests")})
        self.assertIn(window("chat::view::gap_tests"), self.selected("src/testutil/seeds.rs"))

    def test_the_shared_helpers_select_the_window(self):
        """Every window test uses testutil."""
        self.assertEqual(self.selected("src/testutil.rs"), {WHOLE_WINDOW})

    def test_a_core_file_selects_its_package_and_the_modules_that_use_it(self):
        """Users are found through use groups, in both packages above."""
        self.assertEqual(self.selected("crates/agent-core/src/event.rs"),
                         {CORE, using("agent-kit", "git::tests"), using("agent-terminal", "chat::view::cards::tests")})

    def test_a_kit_module_the_window_passes_on_selects_its_users(self):
        """`crate::git` is agent_kit's module, and a user without tests runs its parent's."""
        self.assertEqual(self.selected("crates/agent-kit/src/git.rs"),
                         {KIT, using("agent-terminal", "chat::view::gap_tests", "chat::view::tests")})

    def test_an_embedded_file_selects_the_modules_that_name_it(self):
        """Stylesheets and fixtures belong to the code that reads them."""
        self.assertEqual(self.selected("src/chat/view/style.css"),
                         {using("agent-terminal", "chat::view::gap_tests", "chat::view::tests")})
        self.assertIn(using("agent-core", "adapter::tests"), self.selected("tests/fixtures/real/turn.jsonl"))

    def test_a_file_nothing_names_selects_everything(self):
        """An unknown change is never taken for a small one."""
        self.assertEqual(self.selected("tests/fixtures/real/unused.jsonl"), {"all()"})

    def test_the_toolchain_and_unknown_files_select_everything(self):
        """They can change any test."""
        self.assertEqual(self.selected("rust-toolchain.toml"), {"all()"})
        self.commit()
        self.put("new-kind-of-file", "x")
        self.assertEqual(self.selection(), {"all()"})

    def test_icons_and_the_build_script_select_the_icon_tests(self):
        """The build script only bundles the icons."""
        self.assertEqual(self.selected("build.rs"), {window("icons")})
        self.assertEqual(self.selected("assets/icons/a.svg"), {window("icons")})

    def test_docs_tooling_and_integration_tests_select_the_guard_tests_alone(self):
        """They have no tests beyond those that always run."""
        self.put(".github/workflows/ci.yml", "name: CI\n")
        self.assertEqual(self.selected("README.md", "Makefile", "tests/icons.rs"), set())
        self.assertEqual(self.noted, {".github/workflows/ci.yml", "README.md", "Makefile", "tests/icons.rs"})
        self.assertFalse(self.needs_tests)

    def test_an_added_dependency_leaves_the_choice_to_the_code_using_it(self):
        """New packages change no code that exists."""
        self.put("Cargo.lock", FILES["Cargo.lock"] + '[[package]]\nname = "new"\nversion = "1.0.0"\nsource = "registry"\n')
        self.put("Cargo.toml", FILES["Cargo.toml"].replace('"1.0.0"', '"1.1.0"') + 'new = "1"\n')
        self.put("crates/agent-core/Cargo.toml", FILES["crates/agent-core/Cargo.toml"]
                 + "[target.'cfg(unix)'.dependencies]\nnew = \"1\"\n")
        self.assertEqual(self.selection(), {CORE})

    def test_a_changed_dependency_or_build_setting_selects_everything(self):
        """Both can change any test."""
        self.put("Cargo.lock", FILES["Cargo.lock"].replace('"1.0.0"\nsource', '"1.0.1"\nsource'))
        self.assertEqual(self.selection(), {"all()"})
        self.put("Cargo.lock", FILES["Cargo.lock"])
        self.put("Cargo.toml", FILES["Cargo.toml"] + "[profile.dev]\nopt-level = 1\n")
        self.assertEqual(self.selection(), {"all()"})


class Run(Repository):
    """A whole run, with a shell script standing in for nextest."""

    def run_tool(self, tests, ran=None, base="HEAD"):
        """Runs the tool over a listing of window tests, each run reporting what it was asked for or `ran`."""
        cases = {name: {"ignored": ignored, "filter-match": {"status": "matches"}} for name, ignored in tests.items()}
        suites = {"bin": {"package-name": "agent-terminal", "kind": "bin", "testcases": cases},
                  "icons": {"package-name": "agent-terminal", "kind": "test",
                            "testcases": {"bundled": {"ignored": False, "filter-match": {"status": "matches"}}}}}
        (self.scratch / "all.json").write_text(json.dumps({"rust-suites": suites}))
        stub = self.scratch / "nextest.py"
        stub.write_text(f"""import json, re, sys
suites = json.load(open({str(self.scratch / 'all.json')!r}))["rust-suites"]
words = sys.argv[1:]
wanted = words[words.index("-E") + 1] if "-E" in words else ""
patterns = re.findall(r"kind[(]bin[)] & test[(]/(.*?)/[)]", wanted)
only = "only" in words
for name, suite in suites.items():
    for case, found in suite["testcases"].items():
        picked = "all()" in wanted or name == "icons" or any(re.search(p, case) for p in patterns)
        if wanted and not (picked and found["ignored"] == only):
            found["filter-match"]["status"] = "mismatch"
number = sum(c["filter-match"]["status"] == "matches" for s in suites.values() for c in s["testcases"].values())
if words[1] == "list":
    print(json.dumps({{"rust-suites": suites}}))
else:
    print(f"     Summary [ 0.1s] {{{ran!r} or number}} tests run: passed")
""")
        command = [sys.executable, str(TOOL), "--root", str(self.root), "--base", base, "--parts", "1",
                   "--home", str(self.scratch / "home"), "--logs", str(self.scratch / "logs"),
                   "--", sys.executable, str(stub), "nextest", "run"]
        command = ["sh", "-c", f"cd {shlex.quote(str(self.scratch))} && PATH={shlex.quote(str(self.fake_display()))}:$PATH "
                               + shlex.join(command)]
        return subprocess.run(command, capture_output=True, text=True, timeout=30)

    def fake_display(self):
        """Returns a folder with a stand-in for xvfb-run that only starts the command."""
        folder = self.scratch / "bin"
        folder.mkdir(exist_ok=True)
        wrapper = folder / "xvfb-run"
        wrapper.write_text('#!/bin/sh\nwhile [ "$1" != -- ]; do shift; done\nshift\nexec "$@"\n')
        wrapper.chmod(0o755)
        return folder

    def test_it_runs_the_normal_and_the_display_tests_of_a_change(self):
        """Both kinds run, and their counts are checked."""
        self.selected("src/chat/view/transcript.rs")
        run = self.run_tool({"chat::view::tests::a": False, "chat::view::tests::native_b": True, "config::tests::c": False})
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("selected 2 tests and 1 display tests of 4", run.stdout)
        self.assertIn("nextest selected 2 tests; the parts ran 2", run.stdout)
        self.assertIn("nextest selected 1 tests; the parts ran 1", run.stdout)

    def test_a_change_no_test_matches_fails_and_says_so(self):
        """The guard tests alone are not a pass for changed code."""
        self.selected("src/lonely.rs")
        run = self.run_tool({"config::tests::c": False})
        self.assertEqual(run.returncode, 1)
        self.assertIn("no test matches this change", run.stderr)
        self.assertEqual(run.stdout.splitlines()[-1], "Changed without a test: src/lonely.rs")
        self.assertNotIn("tests run", run.stdout)

    def test_an_asset_whose_users_have_no_tests_fails_alone(self):
        """A file that got no tests is not taken for documentation."""
        self.put("src/lonely.rs", 'const ART: &str = include_str!("../assets/art.txt");\n')
        self.put("assets/art.txt", "a\n")
        self.commit()
        self.selected("assets/art.txt")
        run = self.run_tool({"config::tests::c": False})
        self.assertEqual(run.returncode, 1)
        self.assertEqual(run.stdout.splitlines()[-1], "Changed without a test: assets/art.txt")

    def test_files_without_a_test_are_listed_last_when_others_have_some(self):
        """The run passes, and its last line names them."""
        self.put("src/lonely.rs", 'const ART: &str = include_str!("../assets/art.txt");\n')
        self.put("assets/art.txt", "a\n")
        self.selected("src/chat/view/transcript.rs")
        run = self.run_tool({"chat::view::tests::a": False})
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertEqual(run.stdout.splitlines()[-1], "Changed without a test: assets/art.txt, src/lonely.rs")

    def test_documentation_runs_the_guard_tests_and_passes(self):
        """The one change that needs no test of its own."""
        self.selected("README.md")
        run = self.run_tool({"config::tests::c": False})
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("selected 1 tests and 0 display tests", run.stdout)

    def test_running_fewer_tests_than_selected_fails(self):
        """The count that ran must be the count selected."""
        self.selected("src/chat/view/transcript.rs")
        run = self.run_tool({"chat::view::tests::a": False}, ran=1)
        self.assertEqual(run.returncode, 1)

    def test_a_base_git_does_not_have_fails(self):
        """A missing base is not an empty change."""
        run = self.run_tool({}, base="origin/gone")
        self.assertEqual(run.returncode, 2)
        self.assertIn("git cannot compare", run.stderr)

    def test_no_change_at_all_fails(self):
        """Nothing to test is not a pass."""
        self.assertEqual(self.run_tool({}).returncode, 2)


class ThisRepository(unittest.TestCase):
    """What the selection relies on in the real tree."""

    def test_every_guard_test_exists(self):
        """A renamed guard test would silently stop being one."""
        tree = changed_tests.Tree(ROOT)
        for name in changed_tests.SOURCE_GUARDS:
            module, _, test = name.rpartition("::")
            texts = [source.text for source in tree.sources.values() if source.package == changed_tests.WINDOW
                     and source.module in (module, module.rpartition("::")[0])]
            self.assertTrue(any(re.search(rf"#\[test\]\s+fn {test}\(", text) for text in texts), name)

    def test_a_release_runs_the_whole_suite_and_publishes_only_what_passed(self):
        """Publishing waits for both whole runs, on the release commit."""
        release = (ROOT / ".github/workflows/release.yml").read_text()
        for job, file in (("gate", "quality-gate"), ("coverage", "coverage")):
            call = re.search(rf"\n  {job}:\n((?:    .*\n|\n)+)", release)[1]
            self.assertIn(f"uses: ./.github/workflows/{file}.yml", call)
            self.assertNotIn("with:", call)
        publish = re.search(r"\n  release:\n((?:    .*\n|\n)+)", release)[1]
        self.assertRegex(publish, r"needs: \[.*gate, coverage.*\]")
        for job in ("gate", "coverage"):
            self.assertIn(f"needs.{job}.outputs.tested_commit == github.sha", publish)


if __name__ == "__main__":
    unittest.main()
