#!/usr/bin/env python3
"""Index scripts/README.md from each file's own header block.

Every file directly in `scripts/` is listed with the first sentence of its
header: a comment block after the shebang, a Python module docstring, a Node
block comment, a Markdown heading, or a TOML comment. The header is the one
source for a file's summary; this README section is never edited by hand.

    python3 scripts/generate_scripts_readme.py           # rewrite the index
    python3 scripts/generate_scripts_readme.py --check   # fail if it is stale

`--check` is what the docs and tooling gates run. It writes nothing and exits
non-zero with a diff when a script was added, removed, renamed, or its header
changed since the index was generated.
"""
from __future__ import annotations

import ast
import difflib
from pathlib import Path
import re
import sys

BEGIN = "<!-- BEGIN GENERATED INDEX -->"
END = "<!-- END GENERATED INDEX -->"
README_NAME = "README.md"

# A period inside these is not the end of the first sentence.
ABBREVIATIONS = ("e.g.", "i.e.", "etc.", "vs.", "cf.", "approx.")

# Comment lines that are tool directives, not prose about the file.
DIRECTIVE = re.compile(r"^(shellcheck\b|-\*-|vim?:|!|SPDX-)")

SENTENCE_END = re.compile(r"[.!?](?=\s|$)")


def first_paragraph(text: str) -> str:
    """The first blank-line-separated paragraph, with lines joined."""
    paragraph: list[str] = []
    for line in text.splitlines():
        stripped = line.strip()
        if not stripped:
            if paragraph:
                break
            continue
        paragraph.append(stripped)
    if not paragraph:
        raise ValueError("header block is empty")
    return " ".join(paragraph)


def first_sentence(paragraph: str) -> str:
    """The index entry: one sentence, so a header may explain more below."""
    for match in SENTENCE_END.finditer(paragraph):
        end = match.end()
        if paragraph[:end].lower().endswith(ABBREVIATIONS):
            continue
        return paragraph[:end]
    return paragraph


def comment_paragraph(lines: list[str], prefix: str) -> str:
    """The first prose paragraph of a leading comment block."""
    paragraph: list[str] = []
    for line in lines:
        stripped = line.strip()
        if stripped.startswith("#!"):
            continue
        if stripped.startswith(prefix):
            text = stripped[len(prefix):].strip()
            if DIRECTIVE.match(text):
                continue
            if not text:
                if paragraph:
                    break
                continue
            paragraph.append(text)
            continue
        if not stripped:
            if paragraph:
                break
            continue
        break
    if not paragraph:
        raise ValueError("no header comment block after the shebang")
    return " ".join(paragraph)


def node_paragraph(lines: list[str]) -> str:
    """The first paragraph of a leading `//` or `/** */` comment."""
    for number, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("#!"):
            continue
        if stripped.startswith("/**"):
            block = [stripped.removeprefix("/**")]
            for following in lines[number + 1:]:
                part = following.strip()
                if part.endswith("*/"):
                    block.append(part.removesuffix("*/"))
                    break
                block.append(part.removeprefix("*"))
            return first_paragraph("\n".join(block))
        if stripped.startswith("//"):
            return comment_paragraph(lines[number:], "//")
        if stripped:
            break
    raise ValueError("no header comment after the shebang")


def strip_pep723(lines: list[str]) -> list[str]:
    """Drop an inline-script metadata block; it describes the runtime, not the file."""
    for start, line in enumerate(lines):
        if line.strip() == "# /// script":
            for end in range(start + 1, len(lines)):
                if lines[end].strip() == "# ///":
                    return lines[:start] + lines[end + 1:]
            raise ValueError("unterminated '# /// script' metadata block")
    return lines


def python_paragraph(text: str) -> str:
    """The module docstring, or the leading comment block when there is none."""
    try:
        tree = ast.parse(text)
    except SyntaxError as error:
        raise ValueError(f"cannot parse: {error}") from error
    docstring = ast.get_docstring(tree)
    if docstring:
        return first_paragraph(docstring)
    return comment_paragraph(strip_pep723(text.splitlines()), "#")


def markdown_paragraph(text: str) -> str:
    """The first heading, which is a Markdown file's own title."""
    for line in text.splitlines():
        if line.startswith("# "):
            return line.lstrip("#").strip()
    raise ValueError("no heading")


def header_paragraph(path: Path) -> str:
    text = path.read_text(encoding="utf-8")
    match path.suffix:
        case ".sh":
            return comment_paragraph(text.splitlines(), "#")
        case ".py":
            return python_paragraph(text)
        case ".mjs":
            return node_paragraph(text.splitlines())
        case ".md":
            return markdown_paragraph(text)
        case ".toml":
            return comment_paragraph(text.splitlines(), "#")
        case _:
            raise ValueError(f"no header rule for the {path.suffix or 'extensionless'} file")


def summarize(path: Path) -> str:
    return first_sentence(header_paragraph(path))


def indexed_paths(scripts_dir: Path) -> list[Path]:
    """Every file the index covers: all of scripts/ except the index itself.

    Dotfiles are repository plumbing (`.gitignore`), not developer scripts.
    """
    return sorted(
        (
            path
            for path in scripts_dir.iterdir()
            if path.is_file() and path.name != README_NAME and not path.name.startswith(".")
        ),
        key=lambda path: path.name.lower(),
    )


def render_index(scripts_dir: Path) -> str:
    entries: list[str] = []
    missing: list[str] = []
    for path in indexed_paths(scripts_dir):
        try:
            entries.append(f"- `{path.name}`: {summarize(path)}")
        except ValueError as error:
            missing.append(f"{path.name}: {error}")
    if missing:
        raise ValueError(
            "every file needs a header block of its own:\n  " + "\n  ".join(missing)
        )
    return "\n".join(entries)


def replace_index(readme: str, index: str) -> str:
    if readme.count(BEGIN) != 1 or readme.count(END) != 1:
        raise ValueError(
            f"{README_NAME} must contain exactly one {BEGIN} and one {END}"
        )
    before, rest = readme.split(BEGIN)
    if END not in rest:
        raise ValueError(f"{README_NAME} must contain {BEGIN} before {END}")
    _, after = rest.split(END)
    return f"{before}{BEGIN}\n{index}\n{END}{after}"


def main(argv: list[str]) -> int:
    check = False
    for argument in argv:
        if argument == "--check":
            check = True
        elif argument in ("-h", "--help"):
            print(__doc__)
            return 0
        else:
            print(f"generate_scripts_readme: unknown argument {argument}", file=sys.stderr)
            return 2

    scripts_dir = Path(__file__).resolve().parent
    readme_path = scripts_dir / README_NAME
    try:
        current = readme_path.read_text(encoding="utf-8")
        expected = replace_index(current, render_index(scripts_dir))
    except (OSError, ValueError) as error:
        print(f"generate_scripts_readme: {error}", file=sys.stderr)
        return 1

    if current == expected:
        return 0
    if not check:
        try:
            readme_path.write_text(expected, encoding="utf-8")
        except OSError as error:
            print(f"generate_scripts_readme: {error}", file=sys.stderr)
            return 1
        return 0

    sys.stderr.writelines(
        difflib.unified_diff(
            current.splitlines(keepends=True),
            expected.splitlines(keepends=True),
            fromfile=str(readme_path),
            tofile="generated from the script headers",
            n=1,
        )
    )
    print(
        f"generate_scripts_readme: {README_NAME} is stale; "
        "run python3 scripts/generate_scripts_readme.py",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
