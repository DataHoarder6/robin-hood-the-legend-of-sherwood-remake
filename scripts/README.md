# Developer scripts

Run scripts from the repository root unless their usage says otherwise.
Tests named `test_<driver>.sh` or `test_<module>.py` exercise the corresponding
driver/module with isolated fixtures; they do not imply permission to run a
live corpus or deployment. Concurrency rules — build slots and the one gate in
flight — live in `docs/PARALLEL_AGENTS.md`; suite names and which gate runs where
live in `docs/TESTING.md`.

The index below is generated from each file's own header block by
`scripts/generate_scripts_readme.py`; the docs and tooling gates run its
`--check` mode. Describe a script in its header, never here.

## Index

<!-- BEGIN GENERATED INDEX -->
- `appimage-retain.sh`: Keep exactly two known-good AppImages: the owner's robin-pin and the previous-good rollback target.
- `assert-replay-admission-wasm-memory.sh`: Assert the replay-admission wasm exports one non-shared, bounded memory.
- `audit_replay_payload.py`: Measure an existing corpus using mission_sprite_audit's two JSONL streams.
- `auto-release.sh`: Autonomous MINOR release for the robin-hood-remake repo.
- `autobacklog.sh`: The autonomous work queue: print the next ready item, generate proposals when the queue is empty, promote only low-risk items, and record reviewer verdicts.
- `autonomy-driver.sh`: Run-level orchestrator for one bounded autonomous run of robin-hood-remake.
- `avif_browser_decode_bench.mjs`: Headless-Chrome AVIF decode benchmark + exactness dump (web codec study).
- `backlog-check.sh`: Print the live git state of every docs/BACKLOG.md entry.
- `batch-controller.sh`: Controller for ADR 0009: agents publish readiness keyed by head SHA; one controller assembles a FIFO epoch into its own staging tree, preflights every member with git merge-tree, runs ONE tree-keyed gate, lands through land.sh's remote read-back, and bisects a red batch.
- `benchmark_fog_history.py`: Measure the same simulated Lincoln walk, with normal rollback enabled.
- `build-native.sh`: Build the native game executable.
- `build-slot.sh`: Hold one of a host's build slots for the duration of CMD, and give CMD its share of the cores.
- `build-status.sh`: One-shot, read-only report of the build hosts and the local checkout.
- `build-wasm-threads.sh`: Compatibility wrapper; the shared local/CI build command owns Cargo, threading validation, bindgen naming and optimization.
- `build_identity_signer.sh`: Build the isolated browser identity-signing wasm module.
- `build_robin_hood_engineer_sprites.py`: Build Factorio atlases from the port's hackable Robin Hood sprite data.
- `build_web_shipping_datadir.sh`: Generate the browser shipping datadir from a source datadir.
- `capture_fresh_mission_replays.py`: Capture deterministic fresh-mission runs; publish only complete native traces.
- `capture_parity_subset.sh`: Re-record a chosen subset of parity replays with an explicit input seed per replay.
- `capture_wasm_http_brotli.md`: Capture the runtime server's HTTP Brotli representation
- `capture_wasm_http_brotli.mjs`: Capture Wrangler's actual local HTTP encoding, without deploying anything.
- `cargo-runtime-guard.sh`: DevShell `cargo` wrapper, installed ahead of the pinned toolchain on PATH.
- `check-quality.sh`: Named local/CI suites.
- `check-wasm-release-artifact.sh`: Build the exact wasm-release module the site publishes and prove its contract here.
- `check_asset_boundary.py`: Assert content and offline-tool dependency boundaries, including target edges.
- `check_markdown_links.py`: Validate relative links in tracked Markdown files (stdlib only).
- `clang-wild-linker.sh`: Local-dev linker driver: clang driving the Wild linker (fast links).
- `convert_native_fonts_to_woff2.py`: Convert Robin Hood SBFONT bitmaps losslessly into color WOFF2 fonts.
- `deploy_web_jautis.sh`: Deploy a tag's browser build to the estate's jautis origins.
- `director-loop.sh`: Run bounded director ticks in one process.
- `director-select-issue.sh`: Select exactly one machine-checkable assertion for the next director tick.
- `director-state.sh`: Atomic handoff ledger for the unattended director.
- `director-writeback.sh`: Write one terminal state back to the selected issue.
- `docs-check.sh`: Light doc check: the new/changed doc surface resolves its relative links and backticked repo paths, the scripts index matches the script headers, and the backlog is indexed from docs/README.md.
- `doctor.sh`: Read-only preflight for a checkout shared between agents.
- `extract_dump_entity.py`: Extract per-frame state for one entity from a --dump-jsonl window.
- `find_unreferenced_rust_items.py`: Find Rust functions/methods with no rust-analyzer references.
- `gate-copy-name.sh`: Print the build-copy name for a repository or a pushed tree.
- `gate-lanes.sh`: Run a gate's suites in concurrent lanes on the build host.
- `gate-stamp.sh`: The one source for the batch gate's green stamp: its path, its writer and its validity rule.
- `generate_ferris_overlay.py`: Generate the local Ferris overlay datadir from the Blender source file.
- `generate_missing_knights.py`: Reconstruct the cut blue, black, and green mounted-knight sprite sets.
- `generate_scripts_readme.py`: Index scripts/README.md from each file's own header block.
- `import_fabri18_sprites.py`: Import Fabri18's numbered sprite-bank replacements as an additive mod.
- `install_pinned_avif_tools.sh`: Build the pinned AVIF encoder toolchain used by the web datadir recipe: static avifenc/avifdec from libavif v1.4.2 on libaom v3.15.0.
- `install_pinned_wasm_bindgen.sh`: Install the pinned wasm-bindgen into an absent absolute destination.
- `install_pinned_wasm_tools.sh`: Install the pinned wasm-tools into an absent absolute destination.
- `land.sh`: Land this worktree's HEAD on the fork's integration branch.
- `live-worktrees.sh`: Print the basename of every worktree of the repository this directory is in.
- `optimize_mod_pngs.py`: Run oxipng over mod assets without breaking duplicate-frame hard links.
- `parity_result.py`: Versioned result protocol shared by sweep admission and ledger import.
- `profile_patch_tools.py`: Author standard profile JSON Patches against a canonical profile.cpf.json document.
- `prune-copies.sh`: Remove build copies with no owner, and gate copies past their retention.
- `prune-worktrees.sh`: Retire the worktrees a merge already finished.
- `push-gate.sh`: Gate one push of the integration branch with the suites its diff selects.
- `quality-preflight.sh`: Fail fast with a named tool when a suite cannot possibly run.
- `reconcile-main.sh`: Move this checkout's `main` to the integration ref, keeping the old tip.
- `release-evidence.sh`: Produce the release evidence the autonomous DIRECTOR cannot produce today.
- `release-failure-intake.sh`: Turn a refused release-evidence verdict into one admitted tracker item.
- `release-gate.sh`: Release-time gate: prove H23 in a FULL, loaded multiplayer-e2e run on the build host and leave the evidence the D06 ledger row needs.
- `release-notes.sh`: Two generated notes, one authority each:
- `release-orchestrator.sh`: Idempotent release tail: verify notes -> tag once -> dispatch -> read back native assets -> promote web -> blocking parity -> record RELEASED.
- `release-parity-check.sh`: Blocking release parity gate: one tag must name both the native release and the browser artifact served by the estate.
- `release.sh`: One-command release: leaderboard service to the VPS, then the web game to Cloudflare.
- `remote-check.sh`: Run one scripts/check-quality.sh suite on the build host.
- `render_all_mission_maps.sh`: Render every mission map from external game data.
- `replay-admission-wasm.cargo-config.toml`: Extra link policy for the minimal, non-threaded replay-admission wasm only.
- `replay_evidence.py`: Checksum and sealed-bundle admission; no ledger or scheduling state.
- `replay_schema.py`: Reusable immutable ledger schema (including append-only evidence triggers).
- `replay_state_db.py`: Authoritative SQLite ledger for replay inventory and parity run evidence.
- `run-bounds.sh`: Re-read the pre-run contract's bounds before an autonomous tick, and refuse any edit to the contract itself.
- `run-fixtures.sh`: Run fixture commands concurrently, only the ones a change can affect.
- `run-suites.sh`: Run the quality suites of one gate on one synced copy.
- `run_corpus_work_supervised.sh`: Run one corpus-wide operation under an authoritative SQLite lease.
- `run_distributed_replay_worker.sh`: Claim and attest independent replay records against one SQLite authority.
- `run_fixture_test.py`: Run an explicitly selected ignored Cargo test, refusing empty selections.
- `run_incremental_eof_checks.sh`: Incrementally attest exact EOF for completed native recordings while capture is active.
- `run_native_conversion_prepass.sh`: Normalize one drained parity corpus to native bitcode with durable per-trace evidence.
- `run_native_reblock_snapshot.sh`: Atomically rewrite one immutable snapshot of native parity traces with the runner's block geometry.
- `run_replay_refill_controller.sh`: Keep a digest-bound distributed replay pool supplied as conversion publishes new native artifacts.
- `runtime-hosts.sh`: Hosts where Rust builds are refused.
- `sccache-basedirs.sh`: Print the colon-separated absolute paths of every existing build copy root, or with --remap the per-root rustc remap flags for those roots.
- `session-gate-check.sh`: Fail when a runtime restart can replay a pending runbg call into a second gate: an active session with two or more pending `runbg wait`/`run` tool calls, or a pending wait for a runbg unit that is no longer active.
- `ship-dev.sh`: Build this worktree's dev game on the build host and copy it to the laptop.
- `startup_throttle.mjs`: One paced queue shared by every HTTP response, including worker requests.
- `startup_throttle.test.mjs`: Tests for the shared startup throttle.
- `test_appimage_retain.sh`: Fixture tests for scripts/appimage-retain.sh and the release-worthy predicate in scripts/batch-controller.sh.
- `test_auto_release.sh`: Fixture tests for scripts/auto-release.sh: local git repos, a stub `gh`, and a jq-readable summary.
- `test_autobacklog.sh`: Fixture tests for scripts/autobacklog.sh.
- `test_autonomy_driver.sh`: Fixture tests for scripts/autonomy-driver.sh: the run-level orchestrator.
- `test_backlog_check.sh`: Fixture test for scripts/backlog-check.sh.
- `test_batch_controller.sh`: Fixture tests for scripts/batch-controller.sh: local git repos, stub gate and stub land.
- `test_build_host.sh`: Fixture tests for the build host's client scripts: the slot pool that bounds how many worktree copies compile at once, and the worktree list `--prune` keeps.
- `test_capture_fresh_mission_replays.py`: Fixture tests for capture_fresh_mission_replays.py's capture gates.
- `test_defect_ledger.py`: Read-only checks on docs/DEFECTS.md.
- `test_director_select_issue.sh`: Fixture tests for machine-checked director selection: stub gh, local ledgers.
- `test_director_state.sh`: Fixture tests for the director handoff ledger: real jq, temp files, no network.
- `test_director_writeback.sh`: Fixture tests for the terminal write-back: stub gh, real ledger, no network.
- `test_doctor.sh`: Fixture tests for scripts/doctor.sh: synthetic repositories in a temp dir, no network, no shared checkout, no writes outside the fixture.
- `test_generate_scripts_readme.py`: Tests for generate_scripts_readme.py (stdlib unittest).
- `test_land.sh`: Fixture tests for scripts/land.sh: a synthetic repository pair in a temp dir, no network.
- `test_markdown_links.py`: Tests for check_markdown_links.py (stdlib unittest).
- `test_parity_orchestration.sh`: Fixture-free parity gate: no game assets, GPU, remote hosts, or Rust build.
- `test_parity_result.py`: Protocol regressions independent of proprietary game data and Rust builds.
- `test_portable_linker.py`: Fixture tests for the portable linker driver, clang-wild-linker.sh.
- `test_prepare_next_minor.sh`: Fixture tests for mechanical next-MINOR preparation: synthetic repo, stub notes.
- `test_profile_patch_tools.py`: Fixture tests for profile_patch_tools.py's patch authoring helpers.
- `test_prune_worktrees.sh`: Fixture tests for scripts/prune-worktrees.sh: synthetic repositories in a temp dir, no network, no shared checkout, no writes outside the fixture.
- `test_publisher_short.sh`: Both tag-driven publishers must derive the artifact short from the commit, not from the annotated tag object.
- `test_push_gate.sh`: Fixture tests for scripts/push-gate.sh's tree checks: a synthetic repository in a temp dir, no network.
- `test_quality_suites.py`: Check suite dispatch/coverage without compiling application dependencies.
- `test_reconcile_main.sh`: Fixture tests for scripts/reconcile-main.sh: synthetic repositories in a temp dir, no network.
- `test_release.sh`: Stub test for scripts/release.sh.
- `test_release_evidence.sh`: Fixture tests for scripts/release-evidence.sh.
- `test_release_failure_intake.sh`: Fixture tests for release-failure intake: stub gh, no network.
- `test_release_gate.sh`: Fixture tests for scripts/release-gate.sh.
- `test_release_notes.sh`: Prove scripts/release-notes.sh whats-new is deterministic and quotes only its sources (annotated tags, docs/NEW_FEATURES.md and named commits in a tag's range).
- `test_release_orchestrator.sh`: Fixture tests for the idempotent release tail: stubs for git/gh/curl/promote.
- `test_release_parity.sh`: Fixture tests for the release parity gate.
- `test_remote_check.sh`: Two overlapping remote-check invocations on ONE copy name must never swap the tree a running suite is reading.
- `test_replay_state_db.py`: Focused tests for the authoritative replay-state ledger.
- `test_run_bounds.sh`: Fixture tests for scripts/run-bounds.sh.
- `test_run_corpus_work_supervised.sh`: Fixture tests for run_corpus_work_supervised.sh's corpus lease.
- `test_run_distributed_replay_worker.sh`: Fixture tests for run_distributed_replay_worker.sh's claim and attest paths.
- `test_run_incremental_eof_checks.sh`: Fixture tests for run_incremental_eof_checks.sh.
- `test_run_native_conversion_prepass.sh`: Fixture tests for run_native_conversion_prepass.sh.
- `test_run_replay_refill_controller.sh`: Fixture tests for run_replay_refill_controller.sh.
- `test_session_gate_check.sh`: Fixture test for scripts/session-gate-check.sh.
- `test_ship_dev.sh`: Fixture tests for scripts/ship-dev.sh.
- `test_triage_bug_bundle.py`: Fixture tests for scripts/triage_bug_bundle.py.
- `test_verify_release_tag.sh`: Fixture tests for scripts/release/verify_release_tag.sh: tiny local git repos, no network, no build.
- `test_workspace_hygiene.py`: Read-only repository checks and an isolated agent-launcher fixture.
- `triage_bug_bundle.py`: Turn a bug-report bundle into a row for docs/DEFECTS.md.
- `unattended-metrics.sh`: Print the unattended-loop pilot metrics.
- `vacuous-run.sh`: Vacuous-run guard: a filtered cargo/nextest run that matched zero tests is a failing command, not a green one.
- `validate.sh`: Light validation entry point for doc/backlog invariants.
- `validate_sprite_mods.py`: Validate JSON-patched profiles, hackable RHS references, and PNG data.
- `wasi_run.mjs`: Run a wasm32-wasip1 command binary under node with the filesystem root preopened, e.g. for serial-wasm decode timing of bench examples.
- `wasm-precompressed-worker.mjs`: Experimental probe only: not wired into deployment.
- `wasm-threads.cargo-config.toml`: Extra cargo config for the THREADED wasm build (see scripts/build-wasm-threads.sh).
- `wasm_decode_bench.mjs`: Runner for crates/robin_assets/examples/wasm_decode_bench.rs — see that file's header for the build steps.
- `wasm_decode_bench_chrome.mjs`: Headless-Chrome runner for crates/robin_assets/examples/wasm_decode_bench.rs.
- `wasm_mission_install_chrome.mjs`: End-to-end browser check for the streaming shipping-mission installer.
- `wasm_production_startup_chrome.md`: Production startup benchmark
- `wasm_production_startup_chrome.mjs`: Production startup benchmark: run `pnpm --dir wasm-www build:site` first.
<!-- END GENERATED INDEX -->

## Subdirectories

- `lib/`: shared shell libraries sourced by the drivers above.
- `release/`: native release authoring and publishing; see [`release/README.md`](release/README.md).
- `tests/`: fixture tests for the gate and batch drivers above.
- `validation/`: environment-dependent probes and their isolated harness regressions; they need a display, game data, or a live client.
- `verification/`: the rollback-timeline TLA+ specification and its model-checking inputs.
- `voiceover/`: the Lithuanian voice-over pipeline (`just voiceover-synth`, `just voiceover-pack`, `just voiceover-test`).

## Notes

These scripts may launch long-running processes or write evidence. Read their
usage and select explicit inputs/output roots before running them.
`capture_parity_subset.sh` defaults to the complete tracked `reference-saves/`
tree (see `reference-saves/README.md`); pass an explicit save directory to
capture from elsewhere. The separate ignored `binaries/` artifact checkout
supplies pinned recorders; it is not a source submodule. Never silently rebuild
a recorder whose hash is part of campaign provenance.

The retained replay drivers are the layer built on the SQLite replay-state
database (`replay_state_db.py`, its imports, the drivers that call it, and the
scripts its tests exercise). The completed schema16 campaign's orchestrators,
controllers and capture supervisors, the frozen campaign manifests with
`parity_campaign.py`, the fixed-manifest fixture gate and the release-runner
sweep were removed; recover them from Git history if their provenance is
needed. The completed motion-state worktree driver and fixed 98-case schema15
replacement validator were removed too. Use the current evidence-based drivers
above; old verdict text alone is not current acceptance evidence.

Most asset-authoring tools under this directory require external game data or
Python imaging packages, and are explicit developer tools rather than
automatically launched production code. Keep standalone tools discoverable
instead of treating no importers as proof of dead code.

`../claude-worktree` creates `.worktrees/<name>` on branch `<name>` from `main`
and launches the chosen agent in tmux. Invoke it from the main checkout, pass
the prompt on stdin, and set `AGENT=codex` when appropriate. Cache/data paths
respect `CARGO_HOME` and the XDG directories. Agent sessions and merge helpers
are local tooling; no repository-wide stash operation is safe across worktrees.
