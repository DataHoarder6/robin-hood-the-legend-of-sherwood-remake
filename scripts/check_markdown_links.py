#!/usr/bin/env python3
"""Validate relative links in tracked Markdown files (stdlib only).

Run from anywhere; files come from `git ls-files`, so only tracked Markdown is
checked. A link is local when it has no URI scheme and no query string; its
path (with the fragment removed) must exist relative to the linking file, or
at the repository root when it starts with `/`. External links, mail links,
same-file anchors and query endpoints are not this checker's business.

Backticked tokens are checked too when they claim to be repository paths: the
token must start at a tracked top-level entry, name a file (an extension on
its last segment) and carry no glob or placeholder. A trailing `:line[,line-
line]` citation and a `#fragment` are stripped first. Anything else in code
spans (commands, flags, crate names, generated or external paths) is left
alone, and a path git ignores is not expected in the checkout. This runs for
the files named on the command line (the maintained docs a landing touches);
the argument-less whole-tree audit keeps its sweep of bracketed links over
retained historical and vendor docs.
"""
from __future__ import annotations

import posixpath
import re
import subprocess
import sys
import urllib.parse
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# Inline links/images: [text](target "title") and ![alt](<target with spaces>).
INLINE = re.compile(r"!?\[[^\]]*\]\(\s*(<[^>]*>|[^)\s]+)(?:\s+[\"'(][^)]*)?\)")
# `[^1]:` is a footnote, not a reference link definition.
REFERENCE = re.compile(r"^ {0,3}\[([^\^\]]+)\]:\s*(<[^>]*>|\S+)(?:\s+[\"'(].*)?$")
FENCE = re.compile(r"^\s*(`{3,}|~{3,})")
SCHEME = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")
INLINE_CODE = re.compile(r"`[^`]*`")
CODE_SPAN = re.compile(r"`([^`]+)`")
# A path citation may end in a line reference (`foo.rs:12`, `foo.rs:12,40-44`),
# a symbol reference (`foo.rs:run`, `foo.rs::run`), or an anchor; none of
# these is part of the path.
CITATION = re.compile(
    r"(?::\d[\d,\-]*|(?:::?)[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*)?(?:#.*)?$"
)
# `<name>`, `{a,b}`, `*` and `...` mark a pattern, not a path.
PLACEHOLDER = re.compile(r"[*?<>{}]|\.\.\.|\$\{")


def tracked_top_level() -> set[str]:
    output = subprocess.check_output(["git", "ls-files"], cwd=ROOT, text=True)
    return {line.split("/", 1)[0] for line in output.splitlines() if line}


def is_repo_path(token: str, top_level: set[str]) -> str | None:
    """Return the repository-relative path a backticked token claims, if any."""
    token = token.strip()
    if not token or any(char.isspace() for char in token):
        return None
    if (
        token.startswith(("/", "~"))
        or SCHEME.match(token)
        or PLACEHOLDER.search(token)
    ):
        return None
    path = CITATION.sub("", token)
    if "/" not in path:
        return None
    head, _, tail = path.rpartition("/")
    if not head or not tail or "." not in tail:
        return None
    if path.split("/", 1)[0] not in top_level:
        return None
    return path


def tracked_markdown() -> list[str]:
    output = subprocess.check_output(
        ["git", "ls-files", "--", "*.md"], cwd=ROOT, text=True
    )
    return sorted(line for line in output.splitlines() if line)


def local_target(raw: str) -> str | None:
    target = raw.strip()
    if target.startswith("<") and target.endswith(">"):
        target = target[1:-1]
    target = urllib.parse.unquote(target)
    if not target or SCHEME.match(target) or target.startswith("//"):
        return None  # external, mail, or protocol-relative
    if "?" in target:
        return None  # a query endpoint, not a repository file
    path = target.split("#", 1)[0]
    return path or None  # a same-file anchor needs no file check


def check_file(
    relative: str, top_level: set[str], check_backticked: bool
) -> list[str]:
    text = (ROOT / relative).read_text(encoding="utf-8", errors="replace")
    return check_text(relative, text, top_level, check_backticked)


def check_text(
    relative: str, text: str, top_level: set[str], check_backticked: bool
) -> list[str]:
    errors: list[str] = []
    references: list[tuple[int, str]] = []
    fence: str | None = None

    for lineno, line in enumerate(text.splitlines(), 1):
        marker = FENCE.match(line)
        if marker:
            char = marker.group(1)[0]
            if fence is None:
                fence = char
            elif fence == char:
                fence = None
            continue
        if fence is not None:
            continue
        if check_backticked:
            for span in CODE_SPAN.findall(line):
                errors.extend(check_backtick(relative, lineno, span, top_level))
        code_free = INLINE_CODE.sub("", line)

        definition = REFERENCE.match(code_free)
        if definition:
            references.append((lineno, definition.group(2)))
        for match in INLINE.finditer(code_free):
            errors.extend(check_target(relative, lineno, match.group(1)))

    for lineno, target in references:
        errors.extend(check_target(relative, lineno, target))
    return errors


def check_target(relative: str, lineno: int, raw: str) -> list[str]:
    path = local_target(raw)
    if path is None:
        return []
    if path.startswith("/"):
        resolved = posixpath.normpath(path.lstrip("/"))
    else:
        resolved = posixpath.normpath(
            posixpath.join(posixpath.dirname(relative), path)
        )
    if resolved == ".." or resolved.startswith("../"):
        return []  # points outside the checkout; not a link to a tracked file
    if not (ROOT / resolved).exists():
        return [f"{relative}:{lineno}: missing link target {raw.strip()!r}"]
    return []


_IGNORED: dict[str, bool] = {}


def is_ignored(path: str) -> bool:
    if path not in _IGNORED:
        _IGNORED[path] = (
            subprocess.run(
                ["git", "check-ignore", "-q", "--", path],
                cwd=ROOT,
                check=False,
            ).returncode
            == 0
        )
    return _IGNORED[path]


def check_backtick(
    relative: str, lineno: int, token: str, top_level: set[str]
) -> list[str]:
    path = is_repo_path(token, top_level)
    if path is None or (ROOT / path).exists() or is_ignored(path):
        return []
    return [f"{relative}:{lineno}: missing backticked path {token.strip()!r}"]


def main(argv: list[str] | None = None) -> int:
    # Paths are supplied by the landing gate: it checks the Markdown files a
    # change touches, not the retained historical/vendor docs that already
    # carry known rot. With no arguments this audits the whole tree.
    files = list(argv) if argv else tracked_markdown()
    top_level = tracked_top_level()
    check_backticked = bool(argv)
    errors: list[str] = []
    for relative in files:
        if not (ROOT / relative).is_file():
            errors.append(f"{relative}: not a file in this checkout")
            continue
        errors.extend(check_file(relative, top_level, check_backticked))
    if errors:
        for error in errors:
            print(error)
        print(f"markdown links: {len(errors)} broken relative target(s) in {len(files)} file(s)")
        return 1
    print(f"markdown links: {len(files)} file(s), all relative targets exist")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
