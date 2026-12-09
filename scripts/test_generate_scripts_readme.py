#!/usr/bin/env python3
"""Tests for generate_scripts_readme.py (stdlib unittest).

Run from the repository root:

    python3 -m unittest discover -s scripts -p test_generate_scripts_readme.py
"""
from __future__ import annotations

import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import generate_scripts_readme

GENERATOR = Path(generate_scripts_readme.__file__).resolve()


class GenerateScriptsReadmeTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.scripts = Path(self.temporary.name) / "scripts"
        self.scripts.mkdir()
        shutil.copy(GENERATOR, self.scripts / GENERATOR.name)
        self.readme = self.scripts / "README.md"
        self.readme.write_text(
            "# Scripts\n\n"
            f"{generate_scripts_readme.BEGIN}\n"
            f"{generate_scripts_readme.END}\n",
            encoding="utf-8",
        )

    def write(self, name: str, text: str) -> Path:
        path = self.scripts / name
        path.write_text(text, encoding="utf-8")
        return path

    def run_generator(self, *arguments: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(self.scripts / GENERATOR.name), *arguments],
            capture_output=True,
            text=True,
            check=False,
        )

    def generate(self) -> None:
        result = self.run_generator()
        self.assertEqual(result.returncode, 0, result.stderr)

    def index(self) -> str:
        return self.readme.read_text(encoding="utf-8")

    def test_indexes_every_file_with_its_own_header(self) -> None:
        self.write("zeta.sh", "#!/usr/bin/env bash\n# Last in the index.\nset -euo pipefail\n")
        self.write("alpha.py", '#!/usr/bin/env python3\n"""First in the index. More words."""\n')
        self.write("notes.toml", "# A config companion.\n[section]\n")
        self.generate()
        index = self.index()
        self.assertIn("- `alpha.py`: First in the index.\n", index)
        self.assertIn("- `notes.toml`: A config companion.\n", index)
        self.assertIn("- `zeta.sh`: Last in the index.\n", index)
        self.assertLess(index.index("alpha.py"), index.index("notes.toml"))
        self.assertLess(index.index("notes.toml"), index.index("zeta.sh"))
        self.assertNotIn("- `README.md`", index)

    def test_check_passes_when_the_index_is_current(self) -> None:
        self.write("alpha.sh", "#!/usr/bin/env bash\n# Does one thing.\n")
        self.generate()
        result = self.run_generator("--check")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_check_fails_when_a_header_changes(self) -> None:
        self.write("alpha.sh", "#!/usr/bin/env bash\n# Does one thing.\n")
        self.generate()
        self.write("alpha.sh", "#!/usr/bin/env bash\n# Does another thing.\n")
        result = self.run_generator("--check")
        self.assertEqual(result.returncode, 1)
        self.assertIn("alpha.sh", result.stderr)
        self.assertIn("Does another thing.", result.stderr)
        self.assertIn("stale", result.stderr)

    def test_check_fails_when_a_script_is_added(self) -> None:
        self.write("alpha.sh", "#!/usr/bin/env bash\n# Does one thing.\n")
        self.generate()
        self.write("beta.sh", "#!/usr/bin/env bash\n# Does the next thing.\n")
        result = self.run_generator("--check")
        self.assertEqual(result.returncode, 1)
        self.assertIn("beta.sh", result.stderr)

    def test_check_fails_when_a_script_is_removed(self) -> None:
        self.write("alpha.sh", "#!/usr/bin/env bash\n# Does one thing.\n")
        self.write("beta.sh", "#!/usr/bin/env bash\n# Does the next thing.\n")
        self.generate()
        (self.scripts / "beta.sh").unlink()
        result = self.run_generator("--check")
        self.assertEqual(result.returncode, 1)
        self.assertIn("beta.sh", result.stderr)

    def test_check_does_not_rewrite_the_readme(self) -> None:
        self.write("alpha.sh", "#!/usr/bin/env bash\n# Does one thing.\n")
        self.generate()
        stale = self.index()
        self.write("alpha.sh", "#!/usr/bin/env bash\n# Does another thing.\n")
        self.assertEqual(self.run_generator("--check").returncode, 1)
        self.assertEqual(self.index(), stale)

    def test_a_script_without_a_header_is_named(self) -> None:
        self.write("bare.sh", "#!/usr/bin/env bash\nset -euo pipefail\n")
        result = self.run_generator()
        self.assertEqual(result.returncode, 1)
        self.assertIn("bare.sh", result.stderr)
        self.assertIn("header", result.stderr)

    def test_readme_without_markers_is_refused(self) -> None:
        self.readme.write_text("# Scripts\n", encoding="utf-8")
        result = self.run_generator()
        self.assertEqual(result.returncode, 1)
        self.assertIn(generate_scripts_readme.BEGIN, result.stderr)

    def test_end_marker_before_begin_is_refused_with_a_named_message(self) -> None:
        self.write("alpha.sh", "#!/usr/bin/env bash\n# Does one thing.\n")
        self.readme.write_text(
            "# Scripts\n\n"
            f"{generate_scripts_readme.END}\n"
            f"{generate_scripts_readme.BEGIN}\n",
            encoding="utf-8",
        )
        result = self.run_generator()
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            f"must contain {generate_scripts_readme.BEGIN} before {generate_scripts_readme.END}",
            result.stderr,
        )
        self.assertNotIn("unpack", result.stderr)

    def test_unwritable_readme_is_reported_cleanly(self) -> None:
        self.write("alpha.sh", "#!/usr/bin/env bash\n# Does one thing.\n")
        self.readme.write_text(
            "# Scripts\n\n"
            f"{generate_scripts_readme.BEGIN}\n"
            f"{generate_scripts_readme.END}\n",
            encoding="utf-8",
        )
        self.readme.chmod(0o444)
        self.addCleanup(lambda: self.readme.chmod(0o644))
        result = self.run_generator()
        if result.returncode == 0:
            # Running as root ignores the read-only bit; the clean-error path
            # cannot be exercised on this host.
            self.skipTest("read-only bit is not honoured for this user")
        self.assertEqual(result.returncode, 1)
        self.assertIn("generate_scripts_readme:", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_block_comment_header_in_a_node_script(self) -> None:
        self.write(
            "worker.mjs",
            "/** Experimental probe only.\n * Second line.\n */\nexport {};\n",
        )
        self.generate()
        self.assertIn("- `worker.mjs`: Experimental probe only.\n", self.index())

    def test_a_header_paragraph_keeps_its_abbreviation(self) -> None:
        self.write(
            "build.sh",
            "#!/usr/bin/env bash\n# Build with normal flags, e.g. --release. Then run it.\n",
        )
        self.generate()
        self.assertIn("- `build.sh`: Build with normal flags, e.g. --release.\n", self.index())


if __name__ == "__main__":
    unittest.main()
