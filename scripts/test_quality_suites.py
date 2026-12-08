#!/usr/bin/env python3
"""Check suite dispatch/coverage without compiling application dependencies."""
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
import tomllib
import unittest

from check_asset_boundary import assert_boundary

ROOT = Path(__file__).resolve().parents[1]
RUST_SUITES = (
    "core", "scripting-llvm", "engine", "assets", "protocols", "services", "parity",
    "client", "client-release", "tools", "wasm", "wasm-release", "wasm-tests", "gpu",
    "gpu-gl", "host", "lint",
)


class QualitySuitesTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        self.log = self.directory / "calls.jsonl"
        cargo = self.directory / "cargo"
        cargo.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "with open(os.environ['QUALITY_TEST_CALLS'], 'a') as output:\n"
            "    output.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            "if sys.argv[1] == 'tree': print(sys.argv[sys.argv.index('-p') + 1] + ' v0.1.0')\n"
            "if '--list' in sys.argv and os.environ.get('QUALITY_TEST_LIST_FAILURE'): sys.exit(42)\n"
            "if '--list' in sys.argv and not os.environ.get('QUALITY_TEST_EMPTY_SELECTION'):\n"
            "    print(sys.argv[sys.argv.index('--') - 1] + ': test')\n"
            "    if os.environ.get('QUALITY_TEST_MULTIPLE_SELECTION'): print('another_target::fixture: test')\n",
            encoding="utf-8",
        )
        cargo.chmod(0o755)
        # Suite dispatch, not tool availability: the build host's devShell
        # supplies nextest, so declare it here like the declared build host.
        nextest = self.directory / "cargo-nextest"
        nextest.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        nextest.chmod(0o755)
        self.environment = dict(os.environ)
        self.environment["PATH"] = str(self.directory) + os.pathsep + os.environ["PATH"]
        self.environment["QUALITY_TEST_CALLS"] = str(self.log)
        # These fixtures check suite routing, not host admission. Declare the
        # build host so they stay runnable on the runtime (where the dispatcher
        # refuses gates and points at remote-check.sh).
        self.environment["ROBIN_TEST_HOSTNAME"] = "minipc"
        self.gpu_backend = self.directory / "gpu-backend"
        self.environment["QUALITY_TEST_GPU_BACKEND"] = str(self.gpu_backend)
        xvfb = self.directory / "xvfb-run"
        xvfb.write_text(
            '#!/bin/sh\n[ "$1" = "-a" ] || exit 64\nshift\n'
            'printf "%s\\n" "${WGPU_BACKEND:?}" > "$QUALITY_TEST_GPU_BACKEND"\n'
            'exec "$@"\n'
        )
        xvfb.chmod(0o755)

        # The wasm-release suite builds the published artifact through
        # the browser plan and verifies it. Stub those tools so the suite can be
        # dispatched here without a wasm toolchain, and record their calls.
        self.node_log = self.directory / "node-calls.jsonl"
        self.environment["QUALITY_TEST_NODE_CALLS"] = str(self.node_log)
        node = self.directory / "node"
        node.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, pathlib, sys\n"
            "args = sys.argv[1:]\n"
            "with open(os.environ['QUALITY_TEST_NODE_CALLS'], 'a') as output:\n"
            "    output.write(json.dumps(args) + '\\n')\n"
            "if any('build-runtime.mjs' in a for a in args):\n"
            "    out = pathlib.Path(args[args.index('--out-dir') + 1])\n"
            "    (out / 'robin_bg.wasm').write_bytes(b'\\0asm')\n"
            "    (out / 'robin.js').write_text('// fixture glue')\n",
            encoding="utf-8",
        )
        node.chmod(0o755)
        objdump = self.directory / "wasm-objdump"
        objdump.write_text(
            '#!/bin/sh\n'
            'case " $* " in\n'
            '  *" -j Import "*)\n'
            '    echo " - memory[0] pages: initial=1 max=65536 shared <- ./robin_bg.js.memory"\n'
            '    ;;\n'
            '  *" -j Export "*)\n'
            '    echo \' - func[1] <wasm_multiplayer_compatibility> -> "wasm_multiplayer_compatibility"\'\n'
            '    ;;\n'
            'esac\n'
        )
        objdump.chmod(0o755)
        for name in ("wasm-opt", "wasm-strip"):
            tool = self.directory / name
            tool.write_text("#!/bin/sh\nexit 0\n")
            tool.chmod(0o755)
        bindgen = self.directory / "wasm-bindgen"
        bindgen.write_text('#!/bin/sh\n[ "$1" = --version ] && echo "wasm-bindgen 0.2.129"\n')
        bindgen.chmod(0o755)
        self.environment["ROBINHOOD_WASM_BINDGEN"] = str(bindgen)
        self.environment.pop("ROBINHOOD_DATA_DIR", None)

    def run_suite(self, suite, expected=0):
        result = subprocess.run(
            ["bash", str(ROOT / "scripts/check-quality.sh"), suite],
            cwd=self.directory, env=self.environment, capture_output=True, text=True,
            timeout=15,
        )
        self.assertEqual(result.returncode, expected, result.stderr)

    def calls(self, include_listings=False):
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        return calls if include_listings else [call for call in calls if '--list' not in call]

    def test_every_workspace_crate_has_an_explicit_gate(self):
        for suite in RUST_SUITES:
            self.run_suite(suite)
        packages = {
            call[index + 1]
            for call in self.calls()
            for index, argument in enumerate(call)
            if argument == "-p"
        }
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
        expected = {
            tomllib.loads((ROOT / member / "Cargo.toml").read_text())["package"]["name"]
            for member in workspace["members"]
        }
        self.assertEqual(packages, expected)
        for call in self.calls():
            self.assertIn("--locked", call)
            self.assertNotIn("--all-features", call)
            self.assertNotIn("--target-dir", call)

    def test_testing_table_names_every_package_its_suite_gates(self):
        # docs/TESTING.md's crate-to-gate table is a claim about
        # check-quality.sh; read both sides and fail when either moves alone.
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
        members = {
            tomllib.loads((ROOT / member / "Cargo.toml").read_text())["package"]["name"]
            for member in workspace["members"]
        }
        table = {}
        for line in (ROOT / "docs/TESTING.md").read_text(encoding="utf-8").splitlines():
            cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
            if len(cells) < 3 or not (cells[0].startswith("`") and cells[0].endswith("`")):
                continue
            table[cells[0].strip("`")] = set(re.findall(r"`([^`]+)`", cells[1])) & members
        documented = 0
        for suite in RUST_SUITES:
            if self.log.exists():
                self.log.unlink()
            self.run_suite(suite)
            selected = {
                call[index + 1]
                for call in self.calls()
                for index, argument in enumerate(call)
                # `cargo tree` inspects a dependency graph (boundary checks);
                # it is not a package the suite gates.
                if argument == "-p" and call[0] != "tree"
            }
            if suite not in table:
                self.assertEqual(selected, set(), f"{suite} gates {sorted(selected)} without a table row")
                continue
            documented += 1
            self.assertEqual(table[suite], selected, suite)
        self.assertGreater(documented, 10)

    def test_gate_suites_never_change_rustflags_per_invocation(self):
        # Cargo keeps rustflags out of artifact file names. A suite that adds
        # its own (`--config ...rustflags=...`) overwrites the shared
        # proc-macro and build-script artifacts, and every later suite on the
        # gate copy rebuilds the whole dependency graph.
        for suite in ("format", "lint", "client-release", "engine", "wasm", "wasm-tests", "contracts"):
            self.run_suite(suite)
        for call in self.calls():
            for index, argument in enumerate(call):
                if argument == "--config":
                    self.assertNotIn("rustflags", call[index + 1], call)

    def test_preflight_tool_table_matches_the_suites_nextest_use(self):
        # The workflow installs nextest by asking the preflight table, so the
        # table has to name it for every suite that actually invokes it.
        self.environment["ROBIN_GATE_PACKAGES"] = "robin_util"
        for suite in (*RUST_SUITES, "test"):
            with self.subTest(suite=suite):
                if self.log.exists():
                    self.log.unlink()
                self.run_suite(suite)
                invokes = any(call[0] == "nextest" for call in self.calls())
                tools = subprocess.run(
                    ["bash", str(ROOT / "scripts/quality-preflight.sh"), suite, "--print-tools"],
                    cwd=self.directory, env=self.environment, capture_output=True, text=True,
                    check=True,
                ).stdout.split()
                self.assertEqual(invokes, "cargo-nextest" in tools, suite)

    def test_gate_tests_only_the_changed_packages_with_their_features(self):
        self.environment["ROBIN_GATE_PACKAGES"] = "robin_engine robin_rs robin_highscores"
        self.run_suite("test")
        (call,) = self.calls()
        self.assertEqual(call[:3], ["nextest", "run", "--locked"])
        self.assertEqual([call[i + 1] for i, a in enumerate(call) if a == "-p"],
                         ["robin_engine", "robin_rs", "robin_highscores"])
        self.assertEqual(call[call.index("--features") + 1],
                         "robin_rs/release,robin_highscores/test-support")
        self.environment["ROBIN_GATE_PACKAGES"] = "ALL"
        self.log.unlink()
        self.run_suite("test")
        self.assertIn("--workspace", self.calls()[0])

    def test_gate_wasm_checks_the_client_only_when_it_changed(self):
        # The stub cargo's `tree` reports the browser graph as robin_app alone.
        self.environment["ROBIN_GATE_PACKAGES"] = "robin_engine"
        self.run_suite("wasm-changed")
        self.assertFalse([c for c in self.calls() if c[0] == "check"])
        self.environment["ROBIN_GATE_PACKAGES"] = "robin_app"
        self.log.unlink()
        self.run_suite("wasm-changed")
        (check,) = [c for c in self.calls() if c[0] == "check"]
        self.assertIn("wasm-threads", check[check.index("--features") + 1])

    def test_wasm_gate_does_not_build_the_release_artifact(self):
        self.run_suite("wasm")
        for call in self.calls():
            self.assertNotIn("wasm-release", call)
        self.assertFalse(self.node_log.exists() and self.node_log.read_text().strip())

    def test_client_build_is_a_separate_command(self):
        self.run_suite("client")
        # nextest runs the tests, the doc pass stays on `cargo test` (nextest
        # runs no doctests), and the build is its own command so a running game
        # cannot hang a build.
        self.assertEqual([call[0] for call in self.calls()], ["nextest", "test", "build"])

    def test_wasm_release_builds_and_verifies_the_published_release_artifact(self):
        contract = json.loads((ROOT / "wasm-www/runtime-contract.json").read_text())
        self.run_suite("wasm-release")
        calls = [json.loads(line) for line in self.node_log.read_text().splitlines()]
        self.assertTrue(any(
            any("build-runtime.mjs" in arg for arg in call)
            and "wasm-release" in call
            and "--threads" in call
            for call in calls
        ), f"wasm-release suite did not build the shipped plan: {calls}")
        self.assertTrue(any(
            any("verify-runtime-multiplayer.mjs" in arg for arg in call)
            and call[call.index("--expect-ticket-schema") + 1] == str(contract["ticketSchema"])
            for call in calls
        ), f"wasm-release suite did not verify the artifact schema: {calls}")

    def test_replay_format_boundary_rejects_client_packages(self):
        for package in ("robin_rs", "wgpu", "winit", "kira", "cpal", "ffmpeg-next"):
            with self.assertRaisesRegex(RuntimeError, "contains"):
                assert_boundary("robin_replay_format v0.0.0\n" + package + " v1.0.0",
                                "robin_replay_format", {package})

    def test_content_boundary_rejects_engine_and_empty_graph(self):
        with self.assertRaisesRegex(RuntimeError, "contains"):
            assert_boundary("robin_assets v0.1.0\nrobin_engine v0.1.0", "robin_assets", {"robin_engine"})
        with self.assertRaisesRegex(RuntimeError, "did not include"):
            assert_boundary("", "robin_assets", {"robin_engine"})
        assert_boundary("robin_assets v0.1.0\nrobin_engine_adapter_fixture v0.1.0", "robin_assets", {"robin_engine"})

    def test_offline_tools_boundary_rejects_client(self):
        with self.assertRaisesRegex(RuntimeError, "contains"):
            assert_boundary("robin_modding_tools v0.1.0\nrobin_rs v0.1.0", "robin_modding_tools", {"robin_rs"})
        assert_boundary("robin_modding_tools v0.1.0\nrobin_assets v0.1.0", "robin_modding_tools", {"robin_rs"})

    def test_signer_workspace_dependency_boundary_including_target_and_build_edges(self):
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
        manifests = {}
        for member in workspace["members"]:
            manifest = tomllib.loads((ROOT / member / "Cargo.toml").read_text())
            manifests[manifest["package"]["name"]] = manifest
        visited = set()

        def visit(package):
            if package in visited:
                return
            visited.add(package)
            self.assertIn(package, {"robin_identity_signer", "robin_run_protocol", "robin_run_types", "robin_display_text"})
            manifest = manifests[package]
            tables = [manifest, *manifest.get("target", {}).values()]
            for table in tables:
                for kind in ("dependencies", "build-dependencies"):
                    for name, spec in table.get(kind, {}).items():
                        if isinstance(spec, dict) and spec.get("workspace"):
                            spec = workspace["dependencies"][name]
                        dependency = spec.get("package", name) if isinstance(spec, dict) else name
                        self.assertNotIn(dependency, {"wgpu", "winit", "cpal", "rodio"})
                        if dependency in manifests:
                            visit(dependency)

        visit("robin_identity_signer")
        self.assertEqual(visited, {"robin_identity_signer", "robin_run_protocol", "robin_run_types", "robin_display_text"})

    def test_gpu_gate_explicitly_selects_ignored_execution_test(self):
        self.run_suite("gpu")
        self.assertEqual(self.calls()[0][-3:], ["--", "--ignored", "--exact"])

    def test_services_checks_production_boundary_then_enables_all_fixtures(self):
        self.run_suite("services")
        production, boundary, fixtures = self.calls()
        self.assertEqual(production[0], "check")
        self.assertIn("--lib", production)
        self.assertIn("--bins", production)
        for call in (production, boundary):
            self.assertIn("--no-default-features", call)
            self.assertNotIn("--features", call)
        self.assertIn("--doc", boundary)
        self.assertEqual(fixtures[fixtures.index("--features") + 1],
                         "robin_highscores/test-support")
        manifest = tomllib.loads((ROOT / "crates/robin_highscores/Cargo.toml").read_text())
        self.assertNotIn("test-support", manifest["features"].get("default", []))
        router = next(target for target in manifest["test"] if target["name"] == "router_e2e")
        self.assertEqual(router["required-features"], ["test-support"])

    def test_gl_gate_uses_an_owned_display_and_explicit_backend(self):
        self.run_suite("gpu-gl")
        self.assertEqual(self.gpu_backend.read_text(), "gl\n")
        self.assertEqual(self.calls()[0][-3:], ["--", "--ignored", "--exact"])

    def test_missing_fixture_configuration_fails_before_cargo(self):
        self.run_suite("fixtures-demo", expected=1)
        self.run_suite("fixtures-fullgame", expected=1)
        self.run_suite("fixtures-legacy-linux", expected=1)
        self.assertFalse(self.log.exists())

    def test_legacy_linux_gate_selects_only_its_five_required_fixture_cases(self):
        self.environment["ROBINHOOD_DATA_DIR"] = str(self.directory)
        self.run_suite("fixtures-legacy-linux")
        selections = [
            ("robin_legacy_save", "engine::tests::golden_lincoln_restart_engine_boundary"),
            ("robin_legacy_save", "engine::tests::parses_current_linux_continue_engine_boundary"),
            ("robin_legacy_save", "engine::tests::rejects_sound_source_count_before_allocation"),
            ("robin_engine", "legacy_save::campaign::tests::golden_lincoln_restart_campaign_boundaries"),
            ("robin_engine", "legacy_save::campaign::tests::parses_current_linux_continue_campaign_boundaries"),
        ]
        self.assertEqual(self.calls(), [
            ["test", "--locked", "-p", package, "--lib", name,
             "--", "--ignored", "--exact"]
            for package, name in selections
        ])

    def test_fixture_gates_reject_empty_compiled_selections(self):
        self.environment["ROBINHOOD_DATA_DIR"] = str(self.directory)
        self.environment["QUALITY_TEST_EMPTY_SELECTION"] = "1"
        for suite in ("fixtures-demo", "fixtures-fullgame", "fixtures-legacy-linux"):
            with self.subTest(suite=suite):
                self.run_suite(suite, expected=1)
        self.assertEqual(self.calls(), [])
        self.assertEqual(len(self.calls(include_listings=True)), 3)

    def test_fixture_listing_matches_execution_features_and_selector(self):
        self.environment["ROBINHOOD_DATA_DIR"] = str(self.directory)
        self.run_suite("fixtures-demo")
        calls = self.calls(include_listings=True)
        self.assertEqual(len(calls), 2 * len(self.calls()))
        for listing, execution in zip(calls[::2], calls[1::2]):
            self.assertEqual(listing, [*execution, "--list"])

    def test_fixture_listing_failure_is_not_retried_as_execution(self):
        self.environment["ROBINHOOD_DATA_DIR"] = str(self.directory)
        self.environment["QUALITY_TEST_LIST_FAILURE"] = "1"
        self.run_suite("fixtures-demo", expected=42)
        self.assertEqual(self.calls(), [])
        self.assertEqual(len(self.calls(include_listings=True)), 1)

    def test_exact_fixture_gate_rejects_multiple_compiled_matches(self):
        self.environment["ROBINHOOD_DATA_DIR"] = str(self.directory)
        self.environment["QUALITY_TEST_MULTIPLE_SELECTION"] = "1"
        self.run_suite("fixtures-demo", expected=1)
        self.assertEqual(self.calls(), [])

    def test_converter_fixtures_are_selected_exactly_for_their_distribution(self):
        self.environment["ROBINHOOD_DATA_DIR"] = str(self.directory)
        expected = {
            "fixtures-demo": [
                "tests::authentic_demo_start_sxt_is_a_sixteen_picture",
                "tests::authentic_demo_root_has_exact_typed_edition",
            ],
            "fixtures-fullgame": ["tests::authentic_fullgame_root_has_exact_typed_edition"],
        }
        for suite, names in expected.items():
            with self.subTest(suite=suite):
                if self.log.exists():
                    self.log.unlink()
                self.run_suite(suite)
                calls = [call for call in self.calls() if "convert_datadir" in call]
                self.assertEqual(calls, [
                    ["test", "--locked", "-p", "robin_app", "--features", "tools",
                     "--bin", "convert_datadir", name, "--", "--ignored", "--exact"]
                    for name in names
                ])

    def test_profile_fixtures_select_the_level_data_crate(self):
        self.environment["ROBINHOOD_DATA_DIR"] = str(self.directory)
        expected = {
            "fixtures-demo": [
                "load_demo_profile_cpf",
                "original_cpf_and_exported_document_share_profile_validation",
                "demo_profile_serde_round_trip",
            ],
            "fixtures-fullgame": [
                "load_fullgame_profile_cpf",
                "original_cpf_and_exported_document_share_profile_validation",
            ],
        }
        for suite, names in expected.items():
            with self.subTest(suite=suite):
                if self.log.exists():
                    self.log.unlink()
                self.run_suite(suite)
                selected = [call for call in self.calls()
                            if any(arg.startswith("profiles::tests::") for arg in call)]
                self.assertEqual(selected, [
                    ["test", "--locked", "-p", "robin_level_data", "--lib",
                     f"profiles::tests::{name}", "--", "--ignored", "--exact"]
                    for name in names
                ])

    def test_demo_picture_fixture_explicitly_exercises_archive_adapters(self):
        self.environment["ROBINHOOD_DATA_DIR"] = str(self.directory)
        self.run_suite("fixtures-demo")
        selected = [call for call in self.calls()
                    if "picture::tests::original_demo_dialogue_portraits" in call]
        self.assertEqual(selected, [[
            "test", "--locked", "-p", "robin_assets", "--features", "engine-adapters",
            "--lib", "picture::tests::original_demo_dialogue_portraits",
            "--", "--ignored", "--exact",
        ]])

    def test_host_gate_enables_and_selects_the_real_backend(self):
        self.run_suite("host")
        call = self.calls()[0]
        self.assertEqual(call[call.index("--features") + 1], "hardware-info")
        self.assertEqual(call[-3:], ["--", "--ignored", "--exact"])

    def test_unwind_gate_explicitly_uses_llvm(self):
        self.run_suite("scripting-llvm")
        calls = self.calls()
        self.assertEqual(len(calls), 2)
        for call in calls:
            self.assertTrue(call[call.index("--config") + 1].endswith('.codegen-backend="llvm"'))
        self.assertEqual(calls[0][-2:], ["--", "--ignored"])

    def test_unreferenced_items_scan_is_advisory_and_never_fails(self):
        self.environment["RUST_ANALYZER"] = str(self.directory / "missing-rust-analyzer")
        result = subprocess.run(
            ["bash", str(ROOT / "scripts/check-quality.sh"), "unreferenced-items"],
            cwd=self.directory, env=self.environment, capture_output=True, text=True,
            timeout=15,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("advisory: unreferenced-item scan unavailable", result.stdout)
        self.assertFalse(self.log.exists())

    def test_unknown_suite_fails(self):
        self.run_suite("not-a-suite", expected=2)
        self.assertFalse(self.log.exists())

    def test_browser_requires_an_explicit_executable(self):
        self.environment.pop("CHROME", None)
        self.run_suite("editor-browser", expected=1)

    def test_lifecycle_suites_fail_for_missing_provisioning_without_cargo(self):
        self.environment["ROBIN_LIFECYCLE_EVIDENCE"] = str(self.directory / "browser-evidence")
        self.environment.pop("CHROME", None)
        self.run_suite("browser-audio", expected=1)
        self.environment["ROBIN_LIFECYCLE_EVIDENCE"] = str(self.directory / "native-evidence")
        self.environment.pop("ROBIN_LIFECYCLE_BINARY", None)
        self.run_suite("native-lifecycle", expected=1)
        self.assertFalse(self.log.exists())
        for name in ("browser-evidence", "native-evidence"):
            result = json.loads((self.directory / name / "summary.json").read_text())
            self.assertFalse(result["completed"])
            self.assertIn("error", result)

    def test_browser_failure_stops_even_an_uncooperative_preview(self):
        preview_pid_file = self.directory / "preview.pid"
        self.environment["QUALITY_TEST_PREVIEW_PID"] = str(preview_pid_file)
        chrome = self.directory / "chrome"
        chrome.write_text("#!/bin/sh\nprintf 'fixture Chrome\\n'\n")
        chrome.chmod(0o755)
        self.environment["CHROME"] = str(chrome)
        pnpm = self.directory / "pnpm"
        pnpm.write_text(
            "#!/usr/bin/env python3\n"
            "import os, pathlib, signal, sys, time\n"
            "command = sys.argv[-1]\n"
            "if command == 'serve:browser':\n"
            "    signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
            "    pathlib.Path(os.environ['QUALITY_TEST_PREVIEW_PID']).write_text(str(os.getpid()))\n"
            "    while True: time.sleep(1)\n"
            "sys.exit(42 if command == 'test:browser' else 0)\n"
        )
        pnpm.chmod(0o755)
        curl = self.directory / "curl"
        curl.write_text('#!/bin/sh\ntest -s "$QUALITY_TEST_PREVIEW_PID"\n')
        curl.chmod(0o755)
        try:
            self.run_suite("editor-browser", expected=42)
            preview_pid = int(preview_pid_file.read_text())
            with self.assertRaises(ProcessLookupError):
                os.kill(preview_pid, 0)
        finally:
            # Keep a failed cleanup regression from leaking its own fixture.
            if preview_pid_file.exists():
                try:
                    os.killpg(int(preview_pid_file.read_text()), signal.SIGKILL)
                except ProcessLookupError:
                    pass


    def test_release_authority_is_documented(self):
        """The one-time amendment must grant execution, not edit authority."""
        contract = (ROOT / "docs" / "AUTONOMOUS_RUN_CONTRACT.md").read_text(encoding="utf-8")
        adr = (ROOT / "docs" / "adr" / "0011-autonomous-release.md").read_text(encoding="utf-8")
        director = (ROOT / ".opencode" / "agents" / "director.md").read_text(encoding="utf-8")
        self.assertIn("may execute `scripts/release-orchestrator.sh`", contract)
        self.assertIn("mechanical next-MINOR bump", contract)
        self.assertIn("grants execution of named, human-authored release entry", adr)
        self.assertIn("execute the named release entry points", director)

    def test_director_fixtures_are_gated(self):
        """The unattended loop's fixtures must run in the tooling suite."""
        body = (ROOT / "scripts" / "check-quality.sh").read_text(encoding="utf-8")
        for fixture in (
            "bash scripts/test_director_state.sh",
            "bash scripts/test_director_select_issue.sh",
            "bash scripts/test_director_writeback.sh",
            "bash scripts/tests/director-loop.sh",
            "bash scripts/tests/quality-preflight.sh",
            "bash scripts/test_prepare_next_minor.sh",
            "bash scripts/test_release_orchestrator.sh",
        ):
            with self.subTest(fixture=fixture):
                self.assertIn(fixture, body)

    @staticmethod
    def workflow_step(workflow, name):
        start = workflow.index(f"- name: {name}")
        rest = workflow[start:]
        end = rest.find("\n      - ", 1)
        return rest if end < 0 else rest[:end]

    def test_ci_workflow_runs_the_matrix_it_declares(self):
        workflow = (ROOT / ".github/workflows/rust-quality.yml").read_text(encoding="utf-8")
        matrix = {
            suite.strip()
            for suite in re.search(r"^        suite: \[(.*)\]$", workflow, re.M).group(1).split(",")
        }
        dispatch = (ROOT / "scripts/check-quality.sh").read_text(encoding="utf-8")
        usage = next(line for line in dispatch.splitlines() if line.startswith("    printf 'suites: "))
        suites = set(usage.split("suites: ", 1)[1].rsplit("\\n", 1)[0].split())
        self.assertEqual(matrix - suites, set(), "the CI matrix names a suite check-quality.sh does not")
        self.assertIn("wasm-tests", matrix)
        # The wasm32 target is a prerequisite of every wasm32 suite.
        self.assertIn("wasm-tests", self.workflow_step(workflow, "Install wasm target"))
        # nextest comes from the preflight tool table, never a suite list here.
        nextest = self.workflow_step(workflow, "Install pinned cargo-nextest")
        self.assertIn("quality-preflight.sh", nextest)
        self.assertIn("--print-tools", nextest)
        self.assertNotIn("matrix.suite ==", nextest)
        # The fat-LTO artifact is not a per-PR cost: main pushes and
        # release-plan changes only.
        self.assertIn(
            "RUN_WASM_RELEASE: ${{ github.event_name != 'pull_request' || "
            "needs.release-plan.outputs.wasm-release == 'true' }}",
            workflow,
        )
        self.assertIn("env.RUN_WASM_RELEASE == 'true'", self.workflow_step(workflow, "Run named suite"))


if __name__ == "__main__":
    unittest.main()
