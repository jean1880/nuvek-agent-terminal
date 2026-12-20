#!/usr/bin/env python3
import argparse
import ast
import io
import re
import subprocess
import sys
import tokenize
from dataclasses import dataclass
from pathlib import Path

RUST_KEEP = {"fn", "struct", "enum", "trait", "type", "union", "macro_rules"}
RUST_MODIFIERS = {"pub", "async", "unsafe", "extern", "default", "auto"}
PY_DIRECTIVES = re.compile(r"#\s*(type:|noqa|pragma|pylint:|mypy:|-\*-|fmt:|isort:)")
SH_DIRECTIVES = re.compile(r"#\s*(shellcheck\s|Maintainer:|Contributor:)")
SH_FUNCTION = re.compile(r"^\s*(function\s+)?[A-Za-z_][A-Za-z0-9_:-]*\s*\(\s*\)\s*\{?\s*$")
MAKE_TARGET = re.compile(r"^[A-Za-z0-9_.%$(){}/ -]+:(?!=)")


@dataclass
class Comment:
    """A comment span found in a source file."""

    start: int
    end: int
    kind: str
    line: int


@dataclass
class Finding:
    """A place where a file breaks the comment rule."""

    path: str
    line: int
    message: str


def line_of(text, offset):
    """Returns the 1-based line number of an offset."""
    return text.count("\n", 0, offset) + 1


def rust_comments(text):
    """Returns every comment in Rust source, in order."""
    out = []
    i = 0
    n = len(text)
    prev_ident = False
    while i < n:
        c = text[i]
        if c == "/" and text.startswith("//", i):
            j = text.find("\n", i)
            j = n if j < 0 else j
            if text.startswith("///", i) and not text.startswith("////", i):
                kind = "outer"
            elif text.startswith("//!", i):
                kind = "inner"
            else:
                kind = "plain"
            out.append(Comment(i, j, kind, line_of(text, i)))
            i = j
            prev_ident = False
            continue
        if c == "/" and text.startswith("/*", i):
            depth = 0
            j = i
            while j < n:
                if text.startswith("/*", j):
                    depth += 1
                    j += 2
                elif text.startswith("*/", j):
                    depth -= 1
                    j += 2
                    if depth == 0:
                        break
                else:
                    j += 1
            body = text[i:j]
            if body.startswith("/**") and not body.startswith("/***") and body != "/**/":
                kind = "outer_block"
            elif body.startswith("/*!"):
                kind = "inner"
            else:
                kind = "plain"
            out.append(Comment(i, j, kind, line_of(text, i)))
            i = j
            prev_ident = False
            continue
        if not prev_ident:
            m = re.match(r'(br|cr|r)(#*)"', text[i:i + 300])
            if m:
                close = '"' + m.group(2)
                j = text.find(close, i + m.end())
                i = n if j < 0 else j + len(close)
                prev_ident = False
                continue
            if text.startswith(('b"', 'c"'), i):
                i += 1
                c = '"'
            elif text.startswith("b'", i):
                i += 1
                c = "'"
        if c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            i = j + 1
            prev_ident = False
            continue
        if c == "'":
            if i + 1 < n and text[i + 1] == "\\":
                j = i + 3
                while j < n and text[j] != "'":
                    j += 2 if text[j] == "\\" else 1
                i = j + 1
            elif i + 2 < n and text[i + 2] == "'":
                i += 3
            else:
                i += 1
                while i < n and (text[i].isalnum() or text[i] == "_"):
                    i += 1
            prev_ident = False
            continue
        prev_ident = c.isalnum() or c == "_"
        i += 1
    return out


def skip_space_and_attrs(text, i, comments_at):
    """Returns the offset of the next code token after whitespace, comments and attributes."""
    n = len(text)
    while i < n:
        if text[i].isspace():
            i += 1
        elif i in comments_at:
            i = comments_at[i]
        elif text.startswith("#[", i) or text.startswith("#![", i):
            depth = 0
            while i < n:
                if text[i] == "[":
                    depth += 1
                elif text[i] == "]":
                    depth -= 1
                    if depth == 0:
                        i += 1
                        break
                elif text[i] == '"':
                    i += 1
                    while i < n and text[i] != '"':
                        i += 2 if text[i] == "\\" else 1
                i += 1
        else:
            break
    return i


def rust_item_keeps_doc(text, i):
    """Returns whether the item starting at an offset is a function or a type."""
    words = []
    j = i
    while len(words) < 8 and j < len(text):
        while j < len(text) and text[j].isspace():
            j += 1
        if text.startswith("(", j) and words and words[-1] == "pub":
            j = text.find(")", j) + 1
            continue
        if text.startswith('"', j):
            j = text.find('"', j + 1) + 1
            continue
        m = re.match(r"[A-Za-z_][A-Za-z0-9_]*", text[j:j + 64])
        if not m:
            break
        words.append(m.group(0))
        j += m.end()
    for k, w in enumerate(words):
        if w in RUST_MODIFIERS:
            continue
        if w == "const" and k + 1 < len(words) and words[k + 1] in {"fn", "unsafe", "async", "extern"}:
            continue
        return w in RUST_KEEP
    return False


def doc_groups(text, comments):
    """Returns runs of consecutive `///` lines as lists of comments."""
    groups = []
    for c in comments:
        if c.kind != "outer":
            continue
        if groups and groups[-1][-1].kind == "outer":
            last = groups[-1][-1]
            between = text[last.end:c.start]
            if between.count("\n") == 1 and between.strip() == "":
                groups[-1].append(c)
                continue
        groups.append([c])
    return groups


def analyse_rust(text):
    """Returns the comments to remove and the rule breaks in Rust source."""
    comments = rust_comments(text)
    comments_at = {c.start: c.end for c in comments}
    remove = []
    problems = []
    for c in comments:
        if c.kind in ("plain", "inner"):
            remove.append(c)
            problems.append((c.line, "comment not allowed"))
        elif c.kind == "outer_block":
            remove.append(c)
            problems.append((c.line, "block doc comment not allowed"))
    for group in doc_groups(text, comments):
        nxt = skip_space_and_attrs(text, group[-1].end, comments_at)
        if not rust_item_keeps_doc(text, nxt):
            remove.extend(group)
            problems.append((group[0].line, "doc comment on something that is not a function or type"))
        elif len(group) > 1:
            problems.append((group[0].line, f"doc comment is {len(group)} lines, one allowed"))
        elif text[group[0].start + 3:group[0].end].strip() == "":
            remove.extend(group)
            problems.append((group[0].line, "empty doc comment"))
    return remove, problems


def remove_spans(text, spans):
    """Returns the text with each span removed, dropping lines left empty."""
    spans = sorted(spans)
    out = []
    pos = 0
    for start, end in spans:
        if start < pos:
            continue
        line_start = text.rfind("\n", 0, start) + 1
        line_end = text.find("\n", end)
        line_end = len(text) if line_end < 0 else line_end
        before = text[line_start:start]
        after = text[end:line_end]
        if before.strip() == "" and after.strip() == "":
            out.append(text[pos:line_start])
            pos = min(line_end + 1, len(text))
        elif after.strip() == "":
            cut = start
            while cut > line_start and text[cut - 1] in " \t":
                cut -= 1
            out.append(text[pos:cut])
            pos = end
        else:
            out.append(text[pos:start])
            pos = end
    out.append(text[pos:])
    return "".join(out)


def analyse_python(text):
    """Returns the line spans to remove and the rule breaks in Python source."""
    remove = []
    problems = []
    lines = text.splitlines(keepends=True)
    offsets = [0]
    for ln in lines:
        offsets.append(offsets[-1] + len(ln))
    for tok in tokenize.generate_tokens(io.StringIO(text).readline):
        if tok.type != tokenize.COMMENT:
            continue
        row, col = tok.start
        if row == 1 and tok.string.startswith("#!"):
            continue
        if PY_DIRECTIVES.match(tok.string):
            continue
        start = offsets[row - 1] + col
        remove.append((start, start + len(tok.string)))
        problems.append((row, "comment not allowed"))
    tree = ast.parse(text)
    nodes = [tree] + [n for n in ast.walk(tree) if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef))]
    for node in nodes:
        body = getattr(node, "body", [])
        if not body or not isinstance(body[0], ast.Expr) or not isinstance(getattr(body[0], "value", None), ast.Constant) or not isinstance(body[0].value.value, str):
            continue
        doc = body[0]
        if isinstance(node, ast.Module):
            remove.append((offsets[doc.lineno - 1], offsets[doc.end_lineno]))
            problems.append((doc.lineno, "module docstring not allowed"))
        elif doc.end_lineno > doc.lineno or "\n" in doc.value.value.strip():
            problems.append((doc.lineno, "docstring longer than one line"))
    for node in ast.walk(tree):
        body = getattr(node, "body", None)
        if not isinstance(body, list):
            continue
        for idx, stmt in enumerate(body):
            if idx == 0 and isinstance(node, (ast.Module, ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                continue
            if isinstance(stmt, ast.Expr) and isinstance(getattr(stmt, "value", None), ast.Constant) and isinstance(stmt.value.value, str):
                remove.append((offsets[stmt.lineno - 1], offsets[stmt.end_lineno]))
                problems.append((stmt.lineno, "string used as a comment"))
    return remove, problems


def analyse_hash(text, kind):
    """Returns the line spans to remove and the rule breaks in shell or Makefile source."""
    remove = []
    problems = []
    lines = text.splitlines(keepends=True)
    offset = 0
    heredoc = None
    for idx, ln in enumerate(lines):
        start = offset
        offset += len(ln)
        stripped = ln.strip()
        if heredoc:
            if stripped == heredoc:
                heredoc = None
            continue
        m = re.search(r"<<-?\s*['\"]?([A-Za-z_]+)['\"]?", ln)
        if m and kind == "sh":
            heredoc = m.group(1)
        if not stripped.startswith("#"):
            continue
        if idx == 0 and stripped.startswith("#!"):
            continue
        if SH_DIRECTIVES.match(stripped):
            continue
        nxt = lines[idx + 1] if idx + 1 < len(lines) else ""
        prev = lines[idx - 1].strip() if idx > 0 else ""
        defines = SH_FUNCTION.match(nxt) if kind == "sh" else (MAKE_TARGET.match(nxt) and not nxt.startswith("\t"))
        if defines and not prev.startswith("#"):
            continue
        remove.append((start, offset))
        problems.append((idx + 1, "comment not allowed"))
    return remove, problems


def analyse_css(text):
    """Returns the comment spans to remove and the rule breaks in CSS."""
    remove = []
    problems = []
    for m in re.finditer(r"/\*.*?\*/", text, re.S):
        remove.append((m.start(), m.end()))
        problems.append((line_of(text, m.start()), "comment not allowed"))
    return remove, problems


def kind_of(path):
    """Returns which language rules apply to a tracked file, or None."""
    name = path.name
    if path.parts and path.parts[0] in ("target", "graphify-out"):
        return None
    if "fixtures" in path.parts and path.suffix == ".rs":
        return None
    if path.suffix == ".rs":
        return "rust"
    if path.suffix == ".py":
        return "python"
    if path.suffix in (".sh", ".bash") or name == "PKGBUILD":
        return "sh"
    if name == "Makefile":
        return "make"
    if path.suffix == ".css":
        return "css"
    return None


def analyse(path, text):
    """Returns the spans to remove and the rule breaks for one file."""
    kind = kind_of(path)
    if kind == "rust":
        remove, problems = analyse_rust(text)
        return [(c.start, c.end) for c in remove], problems
    if kind == "python":
        return analyse_python(text)
    if kind in ("sh", "make"):
        return analyse_hash(text, kind)
    if kind == "css":
        return analyse_css(text)
    return [], []


def tracked_files(root):
    """Returns the repository's tracked and untracked-unignored files."""
    out = subprocess.run(["git", "-C", str(root), "ls-files", "--cached", "--others", "--exclude-standard"], capture_output=True, text=True, check=True)
    return [Path(p) for p in out.stdout.splitlines()]


def main():
    """Runs the check or the fix over the repository or the given files."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--fix", action="store_true")
    parser.add_argument("files", nargs="*")
    args = parser.parse_args()
    root = Path(subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True, check=True).stdout.strip())
    paths = [Path(f).resolve().relative_to(root) for f in args.files] if args.files else tracked_files(root)
    findings = []
    for rel in paths:
        if kind_of(rel) is None:
            continue
        full = root / rel
        if not full.is_file():
            continue
        text = full.read_text(encoding="utf-8")
        spans, problems = analyse(rel, text)
        if args.fix and spans:
            full.write_text(remove_spans(text, spans), encoding="utf-8")
            spans, problems = analyse(rel, full.read_text(encoding="utf-8"))
        findings.extend(Finding(str(rel), line, msg) for line, msg in problems)
    for f in findings:
        print(f"{f.path}:{f.line}: {f.message}")
    if findings:
        print(f"{len(findings)} comment rule breaks: only one line above a function or type, saying what it does or is", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
