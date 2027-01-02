#!/usr/bin/env python3
import argparse
import json
import re
import subprocess
import sys
import tomllib
from collections import defaultdict
from dataclasses import dataclass, field
from pathlib import Path

WINDOW = "agent-terminal"
RUNNER = Path(__file__).resolve().with_name("display_parts.py")
SOURCE_GUARDS = ("testutil::guard_tests::gtk_is_initialised_only_through_the_guard",
                 "config::tests::no_agent_config_path_is_hard_coded",
                 "brand::tests::no_copy_of_an_agent_colour_outside_agent_core",
                 "palette::tests::the_stylesheets_name_only_defined_colours",
                 "palette::tests::the_stylesheets_hold_no_literal_colour")
DOCS = re.compile(r"(docs/.*|(?!assets/|src/|crates/|tests/fixtures/).*\.md|LICENSE"
                  r"|\.github/(ISSUE_TEMPLATE/.*|FUNDING\.yml|release\.yml))")
TOOLING = re.compile(r"(Makefile|\.github/.*|tools/.*|tests/qa/.*|packaging/.*|\.config/.*|\.githooks/.*|\.cargo/mutants\.toml"
                     r"|deny\.toml|fuzz/.*|renovate\.json|\.env\.example|\.gitignore|assets/[^/]*\.desktop)")
ICONS = re.compile(r"(build\.rs|assets/icons/.*)")
TEST_MODULE = re.compile(r"#\[cfg\([^\]]*\btest\b[^\]]*\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)")
PLACED_MODULE = re.compile(r"#\[path = \"([^\"]+)\"\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)")
METADATA = {"version", "description", "authors", "license", "repository", "homepage", "readme", "keywords", "categories", "metadata"}
NEW_TARGETS = {"example", "bench", "test", "bin"}


@dataclass(frozen=True)
class Pick:
    """Some tests: a package's, or a target kind's, or those in some modules or with some names."""

    package: str | None = None
    kind: str | None = None
    modules: tuple = ()
    names: tuple = ()

    def pattern(self):
        """Returns the regular expression a test's name must match, or None."""
        if self.modules:
            return f"^({'|'.join(self.modules)})::"
        return f"^({'|'.join(self.names)})$" if self.names else None

    def expression(self):
        """Returns the nextest filter for these tests."""
        parts = [f"package(={self.package})"] if self.package else []
        parts += [f"kind({self.kind})"] if self.kind else []
        parts += [f"test(/{self.pattern()}/)"] if self.pattern() else []
        return f"({' & '.join(parts)})" if parts else "all()"

    def matches(self, package, kind, name):
        """Returns whether a listed test is one of these."""
        return (self.package in (None, package) and self.kind in (None, kind)
                and (not self.pattern() or re.search(self.pattern(), name) is not None))


EVERYTHING = Pick()
GUARDS = (Pick(kind="test"), Pick(WINDOW, names=SOURCE_GUARDS))


@dataclass
class Selection:
    """What a change runs, and why."""

    picks: list = field(default_factory=list)
    notes: list = field(default_factory=list)
    untested: list = field(default_factory=list)
    needs_tests: bool = False

    def settle(self, path):
        """Records a changed file that got neither tests nor a note as one without a test."""
        if all(path != found for found, *_ in [*self.picks, *self.notes]):
            self.needs_tests = True
            self.untested.append(path)

    def add(self, path, reason, pick):
        """Adds tests for a changed file."""
        self.needs_tests = True
        self.picks.append((path, reason, pick))

    def note(self, path, reason):
        """Records a changed file the guard tests and the scripts' tests cover."""
        self.notes.append((path, reason))


@dataclass(frozen=True)
class Source:
    """A Rust file, with the package and module it is."""

    path: str
    package: str
    module: str
    text: str


def first_names(text, root):
    """Returns the first path segment after every `root::`, use groups included."""
    found = set()
    for match in re.finditer(rf"\b{root}::\s*(\w+|\{{)", text):
        if match[1] != "{":
            found.add(match[1])
            continue
        depth, start = 1, match.end()
        for at in range(match.end(), len(text)):
            letter = text[at]
            if depth == 1 and letter in ",}":
                found.update(re.findall(r"^\s*(\w+)", text[start:at]))
                start = at + 1
            depth += (letter == "{") - (letter == "}")
            if not depth:
                break
    return found


def parent_of(module):
    """Returns the module a module is in, with the crate root as an empty name."""
    return module.rpartition("::")[0]


class Tree:
    """The repository's Rust files and their modules."""

    def __init__(self, root):
        """Reads every source file under the root."""
        self.root = root
        texts = {path.relative_to(root).as_posix(): path.read_text(encoding="utf-8")
                 for top in ("src", "tests", "crates") for path in sorted((root / top).rglob("*.rs"))}
        self.placed = {}
        for path, text in texts.items():
            for target, name in PLACED_MODULE.findall(text):
                if "/src/" in f"/{path}":
                    place = (root / path).parent.joinpath(target).resolve().relative_to(root.resolve()).as_posix()
                    self.placed[place] = self.join(self.locate(path)[1], name)
        self.sources = {}
        self.test_modules = defaultdict(set)
        for path, text in texts.items():
            package, module = self.locate(path)
            if module is not None:
                self.sources[path] = Source(path, package, module, text)
                for name in TEST_MODULE.findall(text):
                    self.test_modules[package, module].add(self.join(module, name))
        self.texts = texts

    @staticmethod
    def join(module, name):
        """Returns the path of a module's child."""
        return f"{module}::{name}" if module else name

    def locate(self, path):
        """Returns the package and module of a file, the module None when it is not part of a library or the window."""
        crate = re.fullmatch(r"crates/([^/]+)/(.*)", path)
        package, rest = (crate[1], crate[2]) if crate else (WINDOW, path)
        if not rest.startswith("src/") or not rest.endswith(".rs"):
            return package, None
        if path in self.placed:
            return package, self.placed[path]
        parts = rest.removeprefix("src/").removesuffix(".rs").split("/")
        if parts[-1] == "mod" or parts in (["main"], ["lib"]):
            parts.pop()
        return package, "::".join(parts)

    def in_test_module(self, package, module):
        """Returns whether a module is compiled for tests only."""
        while module:
            if module in self.test_modules[package, parent_of(module)]:
                return True
            module = parent_of(module)
        return False

    def holds_tests(self, package, module):
        """Returns whether a module or one below it has a test."""
        return any("#[test]" in source.text for source in self.sources.values()
                   if source.package == package and f"{source.module}::".startswith(f"{module}::"))

    def own_tests(self, package, module):
        """Returns the modules with a module's own tests, else those of the nearest module above that has some."""
        if module and self.in_test_module(package, module):
            return {module}
        while True:
            found = {name for name in self.test_modules[package, module]
                     if name != "testutil" and self.tested(package, module, name)}
            module = parent_of(module)
            if found or not module:
                return found

    def tested(self, package, module, name):
        """Returns whether a test module declared in a module holds a test, inline or in its own file."""
        inline = any(source.package == package and source.module == module
                     and re.search(rf"mod {name.rpartition('::')[2]} \{{", source.text) and "#[test]" in source.text
                     for source in self.sources.values())
        return inline or self.holds_tests(package, name)

    def users(self, package, module):
        """Returns the files of the packages above that name a library's top module."""
        name = module.partition("::")[0]
        root = package.replace("-", "_")
        if not name:
            return []
        main = self.sources.get("src/main.rs")
        passed_on = main is not None and name in first_names(main.text, root)
        return [source for source in self.sources.values() if source.package != package
                and (name in first_names(source.text, root)
                     or passed_on and source.package == WINDOW and name in first_names(source.text, "crate"))]

    def helper_users(self, package, module, seen):
        """Returns the test modules that use a helper, through other helpers too."""
        seen.add(module)
        name, scope = module.rpartition("::")[2], parent_of(module)
        if re.search(r"(^|_)tests$", name):
            name, scope = "::".join(module.split("::")[-2:]), parent_of(scope)
        if scope.startswith("testutil"):
            scope = ""
        found = set()
        used = re.compile(rf"\b{name}::|\buse\s[^;]*\b{name}\b[^;]*;")
        for source in list(self.sources.values()):
            inside = not scope or f"{source.module}::".startswith(f"{scope}::")
            if source.package != package or source.module in seen:
                continue
            if not (inside and used.search(source.text) or re.search(rf"\b{module}\b", source.text)):
                continue
            if self.in_test_module(package, source.module) and "#[test]" not in source.text:
                found |= self.helper_users(package, source.module, seen)
            else:
                found |= self.own_tests(package, source.module)
        return found


def select_rust(tree, path, selection):
    """Selects the tests of a changed Rust file."""
    package, module = tree.locate(path)
    if package != WINDOW:
        selection.add(path, f"the whole {package} package", Pick(package))
        if module is not None:
            select_users(tree, path, f"{package.replace('-', '_')}::{module.partition('::')[0]}", tree.users(package, module), selection)
        return
    if module is None:
        target = re.fullmatch(r"tests/(\w+)\.rs", path)
        if target:
            selection.note(path, "a repository-wide test, which always runs")
        else:
            select_mentions(tree, path, selection)
        return
    if module == "testutil":
        selection.add(path, "the test helpers every window test uses", Pick(WINDOW))
        return
    if tree.in_test_module(package, module):
        tested = tree.holds_tests(package, module) or path not in tree.sources
        named = re.search(r"(^|_)tests$", module.rpartition("::")[2])
        users = set() if tested and named else tree.helper_users(package, module, set())
        if tested:
            selection.add(path, "the changed tests", Pick(package, "bin", (module,)))
        elif not users:
            users = {parent_of(module)}
        if users:
            selection.add(path, "the tests that use this helper", Pick(package, "bin", tuple(sorted(users))))
        return
    if module:
        selection.add(path, "its module", Pick(package, "bin", (module,)))
    above = tree.own_tests(package, parent_of(module))
    if above:
        selection.add(path, "its parent module's tests", Pick(package, "bin", tuple(sorted(above))))
    elif module and not tree.holds_tests(package, module):
        users = tree.helper_users(package, module, set())
        if users:
            selection.add(path, "no test of its own, so the modules that use it", Pick(package, "bin", tuple(sorted(users))))
    elif not module:
        selection.note(path, "the entry point, without tests of its own")
    includers = [source for source in tree.sources.values() if f'include_str!("{Path(path).name}")' in source.text]
    if not module and includers:
        select_users(tree, path, path, includers, selection)


def select_users(tree, path, used, sources, selection):
    """Selects the own tests of the modules that use something."""
    modules = defaultdict(set)
    for source in sources:
        modules[source.package] |= tree.own_tests(source.package, source.module)
    for package, names in sorted(modules.items()):
        if names:
            selection.add(path, f"{package} modules that use {used}", Pick(package, None, tuple(sorted(names))))


def select_mentions(tree, path, selection):
    """Selects the tests of the files that name a changed file, or everything when none does."""
    name = re.escape(Path(path).name)
    named = [source for source in tree.sources.values() if re.search(rf"[\"/]{name}\"", source.text)]
    crate = re.match(r"crates/([^/]+)/", path)
    if crate:
        selection.add(path, f"the whole {crate[1]} package", Pick(crate[1]))
    if named:
        select_users(tree, path, Path(path).name, named, selection)
    elif not crate:
        selection.add(path, "no source names it, so the whole suite", EVERYTHING)


def manifest_change(old, new, place=()):
    """Returns what a changed Cargo.toml alters in code that exists, or None."""
    for key in sorted({*old, *new}):
        before, after, here = old.get(key), new.get(key), (*place, key)
        if before == after or place == ("package",) and key in METADATA:
            continue
        if before is None and (any(part.endswith("dependencies") for part in here) or here[0] in NEW_TARGETS):
            continue
        if isinstance(before, dict) and isinstance(after, dict):
            found = manifest_change(before, after, here)
        elif before is None and isinstance(after, dict) and here[0] == "target":
            found = manifest_change({}, after, here)
        else:
            found = ".".join(here)
        if found:
            return found
    return None


def lock_change(old, new):
    """Returns the first outside package a Cargo.lock changes or removes, or None."""
    def versions(lock):
        """Returns the versions of each package that comes from outside."""
        found = defaultdict(set)
        for package in lock.get("package", []):
            if "source" in package:
                found[package["name"]].add((package["version"], package.get("checksum")))
        return found
    before, after = versions(old), versions(new)
    return next((name for name in sorted(before) if before[name] != after.get(name)), None)


def select_manifest(path, old, root, selection):
    """Selects the tests of a changed Cargo.toml or Cargo.lock."""
    file = root / path
    compare = lock_change if path == "Cargo.lock" else manifest_change
    before = old(path)
    if before is None or not file.is_file():
        altered = "the file itself"
    else:
        altered = compare(tomllib.loads(before), tomllib.loads(file.read_text(encoding="utf-8")))
    crate = re.match(r"crates/([^/]+)/", path)
    if altered:
        selection.add(path, f"it changes {altered}, so the whole suite", EVERYTHING)
    elif crate:
        selection.add(path, f"the whole {crate[1]} package", Pick(crate[1]))
    else:
        selection.note(path, "it only adds, or changes package details: the code using it selects its own tests")


def select(root, changed, old):
    """Returns the selection for some changed files, reading a file's old text with `old`."""
    tree = Tree(root)
    selection = Selection()
    for path in sorted(changed):
        if re.fullmatch(r"(crates/[^/]+/)?Cargo\.(toml|lock)", path):
            select_manifest(path, old, root, selection)
        elif DOCS.fullmatch(path):
            selection.note(path, "documentation")
        elif TOOLING.fullmatch(path):
            selection.note(path, "tooling, covered by the scripts' own tests and the workflows")
        elif ICONS.fullmatch(path):
            selection.add(path, "the bundled icons", Pick(WINDOW, "bin", ("icons",)))
        elif path.endswith(".rs"):
            select_rust(tree, path, selection)
        elif re.match(r"(src|crates|assets|tests)/", path):
            select_mentions(tree, path, selection)
        else:
            selection.add(path, "no rule covers it, so the whole suite", EVERYTHING)
        selection.settle(path)
    return selection


def picks_of(selection):
    """Returns the distinct picks to run, the guard tests included."""
    picks = [pick for _, _, pick in selection.picks]
    return [EVERYTHING] if EVERYTHING in picks else list(dict.fromkeys([*GUARDS, *picks]))


def describe(pick):
    """Returns a pick in few words."""
    if pick.modules:
        shown = ", ".join(pick.modules[:6])
        return shown + (f" and {len(pick.modules) - 6} more" if len(pick.modules) > 6 else "")
    return f"package {pick.package}" if pick.package else "everything"


def show(selection):
    """Prints the selection with the reason for each part."""
    print("always: the repository-wide tests (tests/, and those that read the source tree)")
    previous = None
    rows = [(path, f"{reason}: {describe(pick)}") for path, reason, pick in selection.picks]
    untested = [(path, "no test found for it") for path in selection.untested]
    for path, line in sorted([*rows, *selection.notes, *untested], key=lambda row: row[0]):
        if path != previous:
            print(path)
        print(f"    {line}")
        previous = path
    sys.stdout.flush()


def git(root, *arguments):
    """Returns the output of a git command."""
    return subprocess.run(["git", "-C", str(root), *arguments], check=True, stdout=subprocess.PIPE, text=True).stdout


def changed_files(root, base):
    """Returns the merge base and the files changed since it, uncommitted ones included."""
    start = git(root, "merge-base", base, "HEAD").strip()
    names = git(root, "diff", "--name-only", "--no-renames", "-z", start) + git(root, "ls-files", "-z", "--others", "--exclude-standard")
    return start, {name for name in names.split("\0") if name}


def old_text(root, commit):
    """Returns a reader of a file's text at a commit, None when it was not there."""
    def read(path):
        """Returns the text of one file."""
        shown = subprocess.run(["git", "-C", str(root), "show", f"{commit}:{path}"], capture_output=True, text=True)
        return None if shown.returncode else shown.stdout
    return read


def listed_tests(command):
    """Returns the package, kind, name and ignored flag of every test a list command gives."""
    listing = subprocess.run(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True, check=True)
    return [(suite["package-name"], suite["kind"], name, case["ignored"])
            for suite in json.loads(listing.stdout)["rust-suites"].values()
            for name, case in suite["testcases"].items() if case["filter-match"]["status"] == "matches"]


def count(tests, picks):
    """Returns how many tests of a listing some picks hold, run normally and under a display."""
    chosen = [ignored for package, kind, name, ignored in tests if any(pick.matches(package, kind, name) for pick in picks)]
    return chosen.count(False), chosen.count(True)


def run(selection, options):
    """Counts the selected tests, runs them and returns the exit status."""
    start = options.command.index("run")
    tests = listed_tests([*options.command[:start], "list", *options.command[start + 1:], "--run-ignored", "all", "--message-format", "json"])
    untested = sorted({*selection.untested, *(path for path, _, _ in selection.picks if not any(
        count(tests, [pick for changed, _, pick in selection.picks if changed == path])))})
    if selection.needs_tests and not any(count(tests, [pick for _, _, pick in selection.picks])):
        print("no test matches this change: add one, or run the whole suite with `make check`", file=sys.stderr)
        status = 1
    else:
        status = run_picks(selection, tests, options)
    if untested:
        print(f"Changed without a test: {', '.join(untested)}", flush=True)
    return status


def run_picks(selection, tests, options):
    """Runs the selected tests, normal then display, and returns the exit status."""
    normal, display = count(tests, picks_of(selection))
    print(f"selected {normal} tests and {display} display tests of {len(tests)}", flush=True)
    status = 0
    expression = " | ".join(pick.expression() for pick in picks_of(selection))
    for name, number, parts, flags in (("normal", normal, 1, []),
                                       ("display", display, options.parts, ["--run-ignored", "only", "--test-threads", "1"])):
        if number:
            status |= subprocess.run([sys.executable, str(RUNNER), "--parts", str(parts), "--expect", str(number), "--name", name,
                                      "--home", str(options.home / name), "--logs", str(options.logs / name), "--", *options.command,
                                      *flags, "--no-tests=pass", "-E", expression]).returncode
    return 1 if status else 0


def parse(arguments):
    """Returns the options, and the nextest command to run the selection with."""
    parser = argparse.ArgumentParser()
    what = parser.add_mutually_exclusive_group(required=True)
    what.add_argument("--base")
    what.add_argument("--guards", action="store_true")
    parser.add_argument("--root", type=Path, default=Path("."))
    parser.add_argument("--parts", type=int, default=0)
    parser.add_argument("--home", type=Path)
    parser.add_argument("--logs", type=Path)
    parser.add_argument("command", nargs="*")
    options = parser.parse_args(arguments)
    if options.command and not (options.home and options.logs):
        parser.error("running needs --home and --logs")
    return options


def main(arguments=None):
    """Prints the selection for a change, and runs it when given a nextest command."""
    options = parse(arguments)
    selection = Selection()
    if options.base:
        try:
            start, changed = changed_files(options.root, options.base)
        except subprocess.CalledProcessError:
            print(f"git cannot compare with {options.base!r}: fetch it, with its history", file=sys.stderr)
            return 2
        if not changed:
            print(f"nothing changed since {start}", file=sys.stderr)
            return 2
        selection = select(options.root, changed, old_text(options.root, start))
    if not options.command:
        show(selection)
        return 0
    return run(selection, options)


if __name__ == "__main__":
    sys.exit(main())
