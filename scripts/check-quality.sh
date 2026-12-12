#!/usr/bin/env bash
# Named local/CI suites. Keep package selections explicit: bare Cargo commands
# intentionally select only the workspace's two small default members.
set -euo pipefail
repository=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd -- "$repository"

# shellcheck source=runtime-hosts.sh
source "$repository/scripts/runtime-hosts.sh"

# Filtered single-test suites run through the vacuous-run guard (named filter
# matching zero tests is a failure, not a green). run_filtered keeps the
# guard's exit-1-on-vacuous and passes cargo's own code through otherwise.
run_filtered() {
    bash "$repository/scripts/vacuous-run.sh" run "$@"
}

# The runtime is not a build host: compiling the workspace there competes with
# the agents that live on it. Every suite goes through the build host via
# scripts/remote-check.sh SUITE. The no-argument call below is the suite listing
# remote-check.sh reads locally to validate names, so it is not guarded.
assert_build_host() {
    local host=${ROBIN_TEST_HOSTNAME:-$(hostname)}
    if is_non_build_runtime "$host"; then
        printf 'check-quality: %s is not a build host; run `scripts/remote-check.sh SUITE` instead (build host: minipc by default)\n' \
            "$host" >&2
        exit 1
    fi
}

if (( $# != 1 )); then
    printf 'usage: bash scripts/check-quality.sh SUITE\n' >&2
    printf 'suites: format lint test wasm-changed core contracts scripting-llvm engine assets protocols services parity parity-cross client client-check client-release tools wasm wasm-release wasm-tests browser-audio native-lifecycle multiplayer-e2e tooling unreferenced-items web editor editor-browser gpu gpu-gl host fixtures-demo fixtures-fullgame fixtures-legacy-linux docs\n' >&2
    exit 2
fi

assert_build_host

# Name a missing tool before any long build. CI installs the same pinned tools
# from flake.nix before calling a suite; a missing binary is a prerequisite
# failure, never a red test result.
bash "$repository/scripts/quality-preflight.sh" "$1"

case "$1" in
    format)
        cargo fmt --all -- --check
        ;;
    lint)
        # Every library and binary of the workspace with the shipping client's
        # `release` feature set, without cfg(test): it type-checks every
        # dependent of a changed crate and reports dead code only the shipped
        # build sees. Test code is compiled by `test`, not linted. `robin_app/release` forwards to `robin_rs/release`;
        # naming `robin_rs/release` directly would also read as robin_parity's
        # `dep/feature` syntax. No `-A`: a lint that is wrong for this code is
        # allowed by name where it fires, with a reason. Never add per-invocation
        # rustflags to a suite: Cargo keeps them out of artifact file names, so
        # a suite with different flags overwrites the shared proc-macro and
        # build-script artifacts (docs/slop/build-time-root-causes.md).
        cargo clippy --locked --workspace --features robin_app/release -- -D warnings
        ;;
    test)
        # The landing gate's tests: the changed packages' own unit and
        # integration tests (ROBIN_GATE_PACKAGES, set by push-gate; ALL for a
        # manifest or toolchain change), run concurrently by nextest. Tests of
        # unchanged dependents do not run; `lint` still type-checks them.
        packages=${ROBIN_GATE_PACKAGES:?test needs ROBIN_GATE_PACKAGES (push-gate sets it)}
        selection=()
        features=()
        if [ "$packages" = ALL ]; then
            selection=(--workspace)
            features=(robin_app/release robin_highscores/test-support)
        else
            for package in $packages; do
                selection+=(-p "$package")
                case $package in
                    robin_rs | robin_app) features+=("$package/release") ;;
                    robin_highscores) features+=(robin_highscores/test-support) ;;
                esac
            done
        fi
        feature_args=()
        if [ ${#features[@]} -gt 0 ]; then
            feature_args=(--features "$(IFS=,; printf '%s' "${features[*]}")")
        fi
        cargo nextest run --locked --no-tests=pass "${selection[@]}" "${feature_args[@]}"
        ;;
    wasm-changed)
        # The landing gate's browser check: the changed packages that are part
        # of the published threaded client, checked for wasm32 in that
        # configuration. The client binary is checked when the client changed.
        packages=${ROBIN_GATE_PACKAGES:?wasm-changed needs ROBIN_GATE_PACKAGES (push-gate sets it)}
        wasm=(--profile wasm-dev --target wasm32-unknown-unknown -Zbuild-std=std,panic_abort
              --config scripts/wasm-threads.cargo-config.toml)
        graph=$(cargo tree --locked --target wasm32-unknown-unknown -e normal -p robin_app \
                --no-default-features --features audio,multiplayer,wasm-threads \
                --prefix none --format '{p}' | awk '{print $1}' | sort -u)
        client=0
        libraries=()
        for package in $( [ "$packages" = ALL ] && printf '%s\n' "$graph" || printf '%s\n' $packages ); do
            grep -qx "$package" <<<"$graph" || continue
            case $package in
                robin_app | robin_rs) client=1 ;;
                *) libraries+=(-p "$package") ;;
            esac
        done
        if [ "$client" = 1 ]; then
            cargo check --locked "${wasm[@]}" -p robin_app --bin robin --no-default-features --features audio,multiplayer,wasm-threads
        elif [ ${#libraries[@]} -gt 0 ]; then
            cargo check --locked "${wasm[@]}" --lib "${libraries[@]}"
        fi
        if [ "$packages" = ALL ] || grep -qw robin_identity_signer <<<"$packages"; then
            cargo check --locked --profile wasm-dev --target wasm32-unknown-unknown -p robin_identity_signer --bin leaderboard_identity_bridge --features identity-signer-bridge
        fi
        ;;
    core)
        cargo test --locked -p robin_build_info -p robin_build_identity -p robin_util -p robin_display_text -p robin_state_hash_derive -p robin_script_types -p robin_spellforge -p robin_lua -p robin_test_support
        ;;
    contracts)
        # The executable Spellforge identity: every NATIVE_REGISTRY definition
        # is part of the ABI, so a signature change without a reviewed golden
        # update must fail the landing.
        cargo test --locked -p robin_spellforge --test abi
        ;;
    wasm-tests)
        # The lifecycle gate's two `cfg(test)`-on-wasm32 checks, run separately
        # from the shipped-artifact `wasm` suite.
        cargo check --locked --profile wasm-dev --target wasm32-unknown-unknown -p robin_rs -p robin_app --no-default-features --features audio --bins --tests
        cargo check --locked --profile wasm-dev --target wasm32-unknown-unknown -p robin_rs -p robin_app --no-default-features --features audio,multiplayer --bins --tests
        ;;
    scripting-llvm)
        # LLVM verifies unwind/destructor semantics, not just panic detection.
        # Cranelift cannot continue through the poison-recovery catch_unwind.
        # Select only fixture-free cases, not every ignored corpus test.
        run_filtered cargo test --locked -p robin_spellforge --lib poisoned_runtime_rebuilds_from_committed_history \
            --config 'profile.test.package.robin_spellforge.codegen-backend="llvm"' -- --ignored
        run_filtered cargo test --locked -p robin_lua --test natives_smoke panic_unwind_detaches_native_session \
            --config 'profile.test.package.robin_lua.codegen-backend="llvm"'
        ;;
    engine)
        # nextest runs every test binary at once; cargo test runs them in turn.
        engine_packages=(-p robin_engine_types -p robin_legacy_save -p robin_level_data -p robin_engine_geometry -p robin_engine_script -p robin_engine)
        cargo nextest run --locked "${engine_packages[@]}"
        cargo test --locked --doc "${engine_packages[@]}"
        ;;
    assets)
        cargo test --locked -p robin_asset_codecs -p robin_assets -p robin_data_io
        cargo test --locked -p robin_assets --no-default-features
        python3 scripts/check_asset_boundary.py
        ;;
    protocols)
        cargo test --locked -p robin_run_types -p robin_run_protocol -p robin_replay_format -p robin_identity_signer
        ;;
    services)
        # Prove the production API lacks raw fixture access before opting in.
        cargo check --locked -p robin_highscores --lib --bins --no-default-features
        cargo test --locked -p robin_highscores --doc --no-default-features
        cargo test --locked -p robin_highscores -p robin_replay_verifier --features robin_highscores/test-support
        ;;
    parity) cargo test --locked -p robin_parity ;;
    client)
        # nextest runs each test in its own process on one scheduler, which is
        # where the wall time goes on a workspace with this many test binaries.
        # It runs no doctests, so they stay on `cargo test`.
        cargo nextest run --locked -p robin_rs -p robin_app
        cargo test --locked -p robin_rs --doc
        cargo build --locked -p robin_app --bin robin
        ;;
    client-check)
        # Compile-only local iteration on the client: no nextest, no release
        # build. The push gate stays authoritative; this is not substituted
        # for `client-release` when landing.
        cargo check --locked -p robin_rs --lib
        cargo check --locked -p robin_app --bins
        ;;
    client-release)
        # The client's tests with the shipping feature set. The binary's code is
        # type-checked by `lint` and compiled here; linking the `robin`
        # executable is CI's `client` suite and the release workflow.
        cargo nextest run --locked -p robin_rs --lib --no-default-features --features release
        ;;
    tools)
        cargo test --locked -p robin_modding_tools
        cargo test --locked -p robin_app --features tools --bin convert_datadir --bin dump_level
        cargo check --locked -p robin_app --features tools --bins --examples
        ;;
    wasm)
        cargo check --locked --profile wasm-dev --target wasm32-unknown-unknown -p robin_identity_signer --bin leaderboard_identity_bridge --features identity-signer-bridge
        # The artifact a browser guest joins with, and the only client
        # configuration published: `wasm-www/scripts/build-runtime.mjs --threads`
        # ships `audio,multiplayer,wasm-threads` (a runtime without multiplayer
        # exports ticket schema 0, so the stable shell refuses every invitation),
        # whose std is rebuilt with atomics. Checked, not linked: the link and the
        # threaded link arguments are proved by `wasm-release`. Unpublished
        # feature sets are not compiled here.
        cargo check --locked -Zbuild-std=std,panic_abort --profile wasm-dev --target wasm32-unknown-unknown --config scripts/wasm-threads.cargo-config.toml -p robin_app --bin robin --no-default-features --features audio,multiplayer,wasm-threads
        ;;
    wasm-release)
        # The shipped wasm-release artifact, built with the repo's plan; the
        # optimized bytes' shared memory, compatibility export and schema are
        # checked. A release-only break cannot hide behind a green wasm-dev
        # compile. It is never part of the gate: fat LTO cannot fit the
        # 60-second budget. CI builds it on every push to main and, on a pull
        # request, only when the release plan changes.
        cargo check --locked --profile wasm-dev --target wasm32-unknown-unknown -p robin_replay_admission_wasm
        bash scripts/check-wasm-release-artifact.sh
        ;;
    browser-audio|native-lifecycle)
        # This delegated gate is the entire suite. Do not retain a suspended
        # shell reader while a long compilation/runtime command is executing.
        exec python3 scripts/validation/lifecycle_gate.py "$1"
        ;;
    multiplayer-e2e)
        # Section 5 of docs/multiplayer/HARNESS.md: provisioned host only, real
        # processes and real signals. Exit 3 (a missing prerequisite) is a suite
        # failure here too — a broken machine must never read as a green run.
        : "${ROBIN_E2E_BINARY:?Set ROBIN_E2E_BINARY to a robin built with --features release}"
        : "${ROBINHOOD_DATA_DIR:?Set ROBINHOOD_DATA_DIR to the game root containing Data/}"
        evidence=${ROBIN_E2E_EVIDENCE:-$(mktemp -d "${TMPDIR:-/tmp}/robin-multiplayer-e2e.XXXXXX")}
        printf 'multiplayer-e2e evidence: %s\n' "$evidence" >&2
        # Two scenarios at a time: a fault fires at frame N, so the width was
        # measured on the build host before it was raised from one. 14 process
        # rows, same binary: 1357 s at --jobs 1, 744 s at --jobs 2 (1.82x), all
        # 14 verdicts "observed" in both runs. Scenarios own their display, data
        # dir and ports. Two leaves room for their game clients on 12 cores;
        # higher widths are unmeasured and may turn core starvation into a
        # timing artefact reported as a defect.
        # The narrow evidence lane (release-evidence.sh --case) names one
        # row here; unset runs the full corpus. Validated fail-closed in
        # release-evidence.sh against the corpus; this suite only forwards.
        only_args=()
        if [ -n "${ROBIN_E2E_ONLY_CASE:-}" ]; then
            only_args=(--only "$ROBIN_E2E_ONLY_CASE")
        fi
        exec python3 scripts/validation/multiplayer_e2e.py \
            --binary "$ROBIN_E2E_BINARY" --data "$ROBINHOOD_DATA_DIR" \
            --snapshot "$(git rev-parse HEAD)" --evidence "$evidence" \
            --jobs "${ROBIN_E2E_JOBS:-2}" "${only_args[@]}"
        ;;
    parity-cross)
        # Linux x Windows replay-hash parity: every recording in the tracked
        # corpus plus any PARITY_REPLAY, one data root, the native binary and the
        # Windows release binary under wine. Provisioned only (licensed data and
        # wine); exit 3 (a missing prerequisite) is a suite failure here, never a
        # green run. Wine is not Windows; see docs/TESTING.md for the limit this
        # proves and the one it does not.
        : "${PARITY_LINUX_BIN:?Set PARITY_LINUX_BIN to a native robin built from the target commit}"
        : "${PARITY_WINDOWS_EXE:?Set PARITY_WINDOWS_EXE to the robin.exe from that commit}"
        : "${PARITY_DATA_DIR:?Set PARITY_DATA_DIR to the game root containing Data/}"
        corpus=scripts/validation/parity_corpus
        mapfile -t replays < <(find "$corpus" -type f \
            \( -name '*.rhrec.jsonl' -o -name '*.rhrec' \) | sort)
        [[ -z "${PARITY_REPLAY:-}" ]] || replays+=("$PARITY_REPLAY")
        if (( ${#replays[@]} == 0 )); then
            printf 'parity-cross: no recorded corpus in %s\n' "$corpus" >&2
            exit 3
        fi
        # Each binary runs from its install directory, which must carry
        # assets/core-datadir. Defaults to the binary's own directory; set these
        # when the binary lives in target/release of a checkout.
        args=(--linux "$PARITY_LINUX_BIN" --windows "$PARITY_WINDOWS_EXE"
              --data-dir "$PARITY_DATA_DIR")
        [[ -n "${PARITY_LINUX_DIR:-}" ]] && args+=(--linux-dir "$PARITY_LINUX_DIR")
        [[ -n "${PARITY_WINDOWS_DIR:-}" ]] && args+=(--windows-dir "$PARITY_WINDOWS_DIR")
        status=0
        for replay in "${replays[@]}"; do
            printf 'parity-cross: %s\n' "$replay"
            rc=0
            python3 scripts/validation/parity_check.py "${args[@]}" --replay "$replay" || rc=$?
            if (( rc != 0 && status == 0 )); then
                status=$rc
            fi
        done
        exit "$status"
        ;;
    gpu)
        # This test also invokes renderer::verify_offscreen_gpu_contract.
        run_filtered env WGPU_BACKEND=vulkan cargo test --locked -p robin_rs --lib gpu_upscale::tests::headless_downlevel_device_executes_every_multipass_profile -- --ignored --exact
        ;;
    gpu-gl)
        run_filtered env WGPU_BACKEND=gl xvfb-run -a cargo test --locked -p robin_rs --lib gpu_upscale::tests::headless_downlevel_device_executes_every_multipass_profile -- --ignored --exact
        ;;
    host)
        run_filtered cargo test --locked -p robin_rs --lib --no-default-features --features hardware-info hardware::tests::native_memory_query_reports_real_total -- --ignored --exact
        ;;
    tooling)
        # The scripts index is generated from every header under scripts/, so
        # any scripts change can stale it; the check is fast and fixture-free.
        python3 scripts/generate_scripts_readme.py --check
        # The maintained doc surface (docs-check) resolves its relative
        # links and backticked repo paths; a dangling path there fails this
        # fast suite instead of waiting for a docs landing. The
        # defect-ledger suite below is likewise fixture-free and in-suite.
        bash scripts/docs-check.sh
        # Curated fixture-free tests: never discover arbitrary scripts that may
        # capture real game sessions or operate a deployed service. They run
        # concurrently, and a landing runs only the ones its diff can affect
        # (scripts/run-fixtures.sh).
        bash scripts/run-fixtures.sh \
            'python3 scripts/test_quality_suites.py' \
            'python3 scripts/test_workspace_hygiene.py' \
            'pnpm --dir scripts/release verify' \
            'node --test wasm-www/scripts/build-runtime.test.mjs' \
            'node --test scripts/validation/supervised.test.mjs' \
            'node --experimental-strip-types --test wasm-www/src/content_cache.test.ts' \
            'node --test scripts/validation/browser-boot.test.mjs' \
            'node --test scripts/validation/campaign-persistence.test.mjs' \
            'node --experimental-strip-types --test wasm-www/src/join_ticket.test.ts' \
            'node --experimental-strip-types --test wasm-www/src/demo_datadir.test.ts' \
            'python3 -m unittest discover -s scripts/validation -p supervised_test.py' \
            'python3 -m unittest discover -s scripts/validation -p campaign_proof_test.py' \
            'test -f scripts/test_portable_linker.py' \
            'python3 -m unittest discover -s scripts -p test_portable_linker.py' \
            'python3 -m unittest discover -s scripts -p test_triage_bug_bundle.py' \
            'python3 -m unittest discover -s scripts -p test_defect_ledger.py' \
            'python3 -m unittest discover -s scripts -p test_markdown_links.py' \
            'python3 -m unittest discover -s scripts -p test_generate_scripts_readme.py' \
            'test -f scripts/validation/save_load_live_test.py' \
            'python3 -m unittest discover -s scripts/validation -p save_load_live_test.py' \
            'python3 -m unittest discover -s scripts/validation -p capture_live_test.py' \
            'python3 -m unittest discover -s scripts/validation -p lifecycle_gate_test.py' \
            'python3 -m unittest discover -s scripts/validation -p namespace_x11_test.py' \
            'python3 -m unittest discover -s scripts/validation -p runtime_evidence_test.py' \
            'python3 -m unittest discover -s scripts/validation -p parity_check_test.py' \
            'python3 -m unittest discover -s scripts/validation -p scenario_corpus_test.py' \
            'python3 -m unittest discover -s scripts/validation -p multiplayer_e2e_test.py' \
            'python3 -m unittest discover -s scripts/validation/tests -p test_campaign_walk.py' \
            'python3 -m unittest discover -s scripts/validation -p display_allocation_test.py' \
            'test -f tools/crash-receiver/test_receiver.py' \
            'python3 -m unittest discover -s tools/crash-receiver -p test_receiver.py' \
            'bash scripts/test_parity_orchestration.sh' \
            'bash scripts/test_publisher_short.sh' \
            'bash scripts/test_release.sh' \
            'bash scripts/test_release_notes.sh' \
            'bash scripts/test_verify_release_tag.sh' \
            'bash scripts/test_doctor.sh' \
            'bash scripts/test_reconcile_main.sh' \
            'bash scripts/test_prune_worktrees.sh' \
            'bash scripts/test_land.sh' \
            'bash scripts/test_session_gate_check.sh' \
            'bash scripts/test_push_gate.sh' \
            'bash scripts/test_release_gate.sh' \
            'bash scripts/test_build_host.sh' \
            'bash scripts/test_remote_check.sh' \
            'bash scripts/test_ship_dev.sh' \
            'bash scripts/tests/gate-shared-fifo.sh' \
            'bash scripts/tests/run-suites.sh' \
            'bash scripts/tests/vacuous-run.sh' \
            'bash scripts/tests/gate-lanes.sh' \
            'bash scripts/tests/run-fixtures.sh' \
            'bash scripts/test_director_state.sh' \
            'bash scripts/test_director_select_issue.sh' \
            'bash scripts/test_director_writeback.sh' \
            'bash scripts/tests/director-loop.sh' \
            'bash scripts/tests/quality-preflight.sh' \
            'bash scripts/test_prepare_next_minor.sh' \
            'bash scripts/test_release_orchestrator.sh'
        ;;
    unreferenced-items)
        # Advisory review queue, never a gate: rust-analyzer cannot see every
        # macro/feature/callback reference, so this always exits 0 and only
        # reports a count (or why the scan was unavailable). The full JSON
        # report is kept only when UNREFERENCED_ITEMS_REPORT names a path.
        report=${UNREFERENCED_ITEMS_REPORT:-}
        if [[ -z "$report" ]]; then
            report=$(mktemp)
            trap 'rm -f -- "$report"' EXIT
        fi
        scan_status=0
        python3 scripts/find_unreferenced_rust_items.py --json --output "$report" crates \
            >/dev/null || scan_status=$?
        if count=$(python3 -c 'import json, sys; print(len(json.load(open(sys.argv[1]))))' \
            "$report" 2>/dev/null)
        then
            printf 'advisory: %s unreferenced Rust functions/methods (review queue, not a failure)\n' \
                "$count"
        else
            printf 'advisory: unreferenced-item scan unavailable (exit %s); is rust-analyzer installed?\n' \
                "$scan_status"
        fi
        ;;
    docs)
        # Relative links in the Markdown a landing touches. The gate supplies
        # the changed paths; without them this audits every tracked Markdown
        # file, including retained historical docs with known rot.
        doc_paths=()
        if [ -n "${ROBIN_DOCS_CHECK_PATHS:-}" ]; then
            read -r -a doc_paths <<< "$ROBIN_DOCS_CHECK_PATHS"
        fi
        python3 scripts/check_markdown_links.py "${doc_paths[@]}"
        ;;
    web) pnpm --dir wasm-www verify:web ;;
    editor) pnpm --dir level-editor verify ;;
    editor-browser)
        : "${CHROME:?Set CHROME to the Chrome/Chromium executable}"
        "$CHROME" --version
        pnpm --dir level-editor build:browser
        if curl --silent --max-time 1 http://127.0.0.1:5181/tests/lifecycle.html >/dev/null; then
            printf 'port 5181 already serves HTTP; stop that preview before running the browser gate\n' >&2
            exit 1
        fi
        preview_log=$(mktemp "${TMPDIR:-/tmp}/robin-editor-preview.XXXXXX")
        preview_pid=
        cleanup_preview() {
            if [[ -n "$preview_pid" ]]; then
                kill -- "-$preview_pid" 2>/dev/null || true
                for _attempt in {1..10}; do
                    kill -0 "$preview_pid" 2>/dev/null || break
                    sleep 0.1
                done
                kill -KILL -- "-$preview_pid" 2>/dev/null || true
                wait "$preview_pid" 2>/dev/null || true
            fi
            cat -- "$preview_log"
            rm -f -- "$preview_log"
        }
        trap cleanup_preview EXIT
        trap 'exit 130' INT
        trap 'exit 143' TERM
        setsid pnpm --dir level-editor serve:browser >"$preview_log" 2>&1 &
        preview_pid=$!
        preview_ready=0
        for _attempt in {1..30}; do
            if curl --fail --silent --max-time 1 http://127.0.0.1:5181/tests/lifecycle.html >/dev/null; then
                preview_ready=1
                break
            fi
            if ! kill -0 "$preview_pid" 2>/dev/null; then
                printf 'editor preview exited before becoming ready\n' >&2
                exit 1
            fi
            sleep 1
        done
        if [[ "$preview_ready" != 1 ]]; then
            printf 'editor preview did not become ready\n' >&2
            exit 1
        fi
        timeout --signal=TERM --kill-after=10s 120s pnpm --dir level-editor test:browser
        ;;
    fixtures-demo)
        : "${ROBINHOOD_DATA_DIR:?Set ROBINHOOD_DATA_DIR to the Leicester demo root containing Data/}"
        python3 scripts/run_fixture_test.py --locked -p robin_level_data --lib profiles::tests::load_demo_profile_cpf -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_level_data --lib profiles::tests::original_cpf_and_exported_document_share_profile_validation -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_level_data --lib profiles::tests::demo_profile_serde_round_trip -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_rs --lib font::tests::test_parse_real_tfn -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_assets --lib frame_holder::tests::test_initialize_sprite_bank_from_game_data -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_assets --lib frame_holder::tests::test_sprite_bank_packed_data_present -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_assets --lib frame_holder::tests::test_validate_all_sprite_bank_streams -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_assets --features engine-adapters --lib picture::tests::original_demo_dialogue_portraits -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_assets demo_script -- --ignored
        python3 scripts/run_fixture_test.py --locked -p robin_app --features tools --bin convert_datadir tests::authentic_demo_start_sxt_is_a_sixteen_picture -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_app --features tools --bin convert_datadir tests::authentic_demo_root_has_exact_typed_edition -- --ignored --exact
        ;;
    fixtures-fullgame)
        : "${ROBINHOOD_DATA_DIR:?Set ROBINHOOD_DATA_DIR to the full-game root containing Data/}"
        python3 scripts/run_fixture_test.py --locked -p robin_level_data --lib profiles::tests::load_fullgame_profile_cpf -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_level_data --lib profiles::tests::original_cpf_and_exported_document_share_profile_validation -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_assets fullgame_scripts -- --ignored
        python3 scripts/run_fixture_test.py --locked -p robin_app --features tools --bin convert_datadir tests::authentic_fullgame_root_has_exact_typed_edition -- --ignored --exact
        ;;
    fixtures-legacy-linux)
        : "${ROBINHOOD_DATA_DIR:?Set ROBINHOOD_DATA_DIR to the Linux i386 v48 root containing the required profile.cpf and profile saves}"
        python3 scripts/run_fixture_test.py --locked -p robin_legacy_save --lib engine::tests::golden_lincoln_restart_engine_boundary -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_legacy_save --lib engine::tests::parses_current_linux_continue_engine_boundary -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_legacy_save --lib engine::tests::rejects_sound_source_count_before_allocation -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_engine --lib legacy_save::campaign::tests::golden_lincoln_restart_campaign_boundaries -- --ignored --exact
        python3 scripts/run_fixture_test.py --locked -p robin_engine --lib legacy_save::campaign::tests::parses_current_linux_continue_campaign_boundaries -- --ignored --exact
        ;;
    *) printf 'unknown quality suite: %s\n' "$1" >&2; exit 2 ;;
esac
