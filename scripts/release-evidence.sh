#!/usr/bin/env bash
# Produce the release evidence the autonomous DIRECTOR cannot produce today.
#
#   scripts/release-evidence.sh <candidate-commit> [version]
#   scripts/release-evidence.sh --case <ID> <candidate-commit> [version]
#
# `--case <ID>` is the narrow per-change lane: build, then run that one
# process row only (`--only <ID>`), skipping the corpus re-record, the
# Windows exe/parity-cross stage and the full release gate, and print the
# same machine-readable verdict lines for that case. An unknown case id
# fails closed naming the valid process-row ids. Full evidence at land
# stays the default (no `--case`), byte-identical behaviour.
#
# Steps, each of which fails closed with a named reason:
#   1. build the Linux release binary from the candidate on the build host;
#   2. obtain robin.exe from native-release.yml and verify its --version sha;
#   3. detect a stale parity corpus, re-record it with that binary and commit
#      the replacement by pathspec (schema maintenance, not gate gaming);
#   4. run parity-cross with all six PARITY_* variables forwarded;
#   5. run release-gate.sh, fetch its summary.json, generate the note with
#      release-notes.sh and commit it by pathspec;
#   6. print the machine-readable paths the driver consumes.
#
# This script NEVER tags, pushes a tag or deploys web. auto-release.sh keeps
# those actions. LIBCLANG_PATH comes from the devShell (`nix develop`), never
# from a value invented here, and Cargo's target directory is never redirected.
set -euo pipefail

exec </dev/null

repository=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
cd -- "$repository"

usage() {
    printf 'usage: scripts/release-evidence.sh <candidate-commit> [version]\n' >&2
    printf '       scripts/release-evidence.sh --case <ID> <candidate-commit> [version]\n' >&2
    exit 2
}

refused() { # REASON
    printf 'VERDICT refused reason=%s\n' "$1"
    printf 'release-evidence: %s\n' "$1" >&2
    exit 1
}
die() { refused "$1"; }

case_id=
domain_hash_log_line=
case ${ROBIN_DOMAIN_HASH_LOG:-} in
    ''|0|1) ;;
    *) printf 'release-evidence: ROBIN_DOMAIN_HASH_LOG must be unset, 0 or 1\n' >&2; exit 2 ;;
esac
if [ -n "${ROBIN_DOMAIN_HASH_LOG:-}" ]; then
    domain_hash_log_line="export ROBIN_DOMAIN_HASH_LOG=\"${ROBIN_DOMAIN_HASH_LOG}\""
fi
if [[ ${1:-} == --case ]]; then
    [ $# -ge 3 ] || usage
    case_id=$2
    shift 2
fi
[ $# -ge 1 ] || usage
[ $# -le 2 ] || usage
candidate_input=$1
version=${2:-}

scripts=${ROBIN_RELEASE_SCRIPTS:-$repository/scripts}
host=${ROBIN_BUILD_HOST:-minipc}
gh_repo=${ROBIN_RELEASE_REPO:-DataHoarder6/robin-hood-the-legend-of-sherwood-remake}
data_dir=${ROBIN_RELEASE_DATA_DIR:-"~/Games/robin-hood/game"}
corpus=scripts/validation/parity_corpus
corpus_schema=crates/robin_run_types/src/lib.rs
fixture_sherwood=crates/robin_app/tests/fixtures/scenario_spec_sherwood_hq.json

for tool in git jq python3 ssh scp; do
    command -v "$tool" >/dev/null || die "missing-tool:$tool"
done

# The valid `--case` ids are the corpus's process rows — the same source
# the full gate validates against, so an unknown id fails here naming
# them rather than deep in a build. Resolved before any build.
process_rows() {
    python3 -B - "$repository/scripts/validation" <<'PY'
import json
import sys
sys.path.insert(0, sys.argv[1])
import scenario_corpus
_, scenarios = scenario_corpus.load_corpus()
rows = sorted(identifier for identifier, (_, document) in scenarios.items()
              if (document.get("proves") or {}).get("layer") == "process")
if not rows:
    print("no process-layer rows", file=sys.stderr)
    raise SystemExit(1)
print(" ".join(rows))
PY
}
if [ -n "$case_id" ]; then
    valid_cases=$(process_rows) || die 'gate-process-rows-unavailable'
    case " $valid_cases " in
        *" $case_id "*) ;;
        *) die "unknown-case:$case_id valid:$valid_cases" ;;
    esac
fi

# The candidate must be the checked-out commit: release-gate.sh enforces the
# same equality, and a binary built from a different tree would carry a sha
# nobody is tagging.
git rev-parse --verify -q "$candidate_input^{commit}" >/dev/null ||
    die "not-a-commit:$candidate_input"
candidate=$(git rev-parse --verify "$candidate_input^{commit}")
short=${candidate:0:12}
[[ $short =~ ^[0-9a-f]{12}$ ]] || die 'candidate-has-no-12-hex-sha'
head=$(git rev-parse HEAD)
[ "$head" = "$candidate" ] || die "candidate-not-head:$short"

if [ -z "$version" ]; then
    version=$(
        awk '
            /^\[package\]/ { in_package = 1; next }
            /^\[/ { in_package = 0 }
            in_package && /^version = "/ { gsub(/"/, "", $3); print $3; exit }
        ' crates/robin_rs/Cargo.toml
    )
fi
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "bad-version:$version"

for item in "$data_dir"; do
    case $item in '~/'* | /*) ;; *) die "remote-path-not-absolute:$item" ;; esac
    case $item in *[!A-Za-z0-9._/~+-]*) die "unsupported-remote-path:$item" ;; esac
done

# The prune keep-names are defined once in gate-copy-name.sh
# (gate-shared, e2e): the names the build-host prune timer always keeps.
# A per-sha copy is deleted mid-build when the timer fires during a long
# build, so this script builds in the keeper copy and registers both
# keepers as worktrees for the run's lifetime (below).
mapfile -t prune_keep_names < <(bash "$scripts/gate-copy-name.sh" --keep-names)
copy_name=${prune_keep_names[0]}
printf 'release-evidence: prune keep-names: %s\n' "${prune_keep_names[*]}" >&2
binary=''
win_exe_host=''
gate_candidate=$candidate
# The summary is this script's hand-over to autonomy-driver/auto-release: the
# printed path is consumed after this process exits, so it must live in
# persistent state (XDG_STATE_HOME), not the ephemeral tmp the EXIT trap
# would delete. The gate/parity logs stay in tmp and are always cleaned.
summary_dir=${ROBIN_RELEASE_SUMMARY_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/robin-release-evidence/run-$short}
summary_file=$summary_dir/summary.json
summary_preserved=0
parity_log=${TMPDIR:-/tmp}/robin-release-parity-$short.log
gate_log=${TMPDIR:-/tmp}/robin-release-gate-$short.log

# Resolve a build-host evidence path to an absolute one and refuse any path
# inside a synced copy root (remote-check copies under ~/build/robin/<copy>
# and ~/build/robin-gate/). A quoted "~/..." never expands for the remote
# runner, which resolved it CWD-relative inside the e2e checkout — and a
# concurrent `--sync e2e` rsync --delete then destroyed the live case dir
# (H39 twice, 2026-12-12). Expanded against $HOST_HOME, which the caller
# fetches from the build host before any evidence use.
expand_evidence() { # PATH -> absolute path, or die evidence-inside-sync-root
    local path=$1
    case $path in
        '~/'*) path=$HOME_BASIS/${path#\~/} ;;
        /*) ;;
        *) die "evidence-bad-path:$path" ;;
    esac
    case $path in
        *[!A-Za-z0-9._/~+-]*) die "evidence-bad-path:$path" ;;
    esac
    case $path in
        "$HOME_BASIS"/build/robin/* | "$HOME_BASIS"/build/robin-gate/* | \
        ~/build/robin/* | ~/build/robin-gate/*)
            die "evidence-inside-sync-root:$path" ;;
    esac
    printf '%s\n' "$path"
}

# The hourly prune keeps only build copies whose name matches a live local
# worktree. Without one, it deletes this script's private copy mid-compile
# (observed 2026-11-24: "No such file or directory" while building robin_rs).
# Register each copy name this run syncs as a worktree for the run's
# lifetime, then remove it: gate-shared for the release build, and the
# e2e checkout the release gate runs the corpus in. The e2e copy was
# unowned, and the prune deleted it between its sync and the first rows
# (2026-12-11: 21 rows failed on the missing checkout).
keep_worktrees=()
# Registration is idempotent across restarts: a previous run killed before
# its EXIT trap leaves either a registered worktree or a plain stale dir at
# the path, and the old `[ ! -d "$keep_path/.git" ]` guard (a worktree's .git
# is a file, not a dir) let `git worktree add` refuse the stale path, dying
# in seconds with keep-worktree-failed before any game process started.
# Consult the worktree list: registered at the candidate -> reuse; anything
# else at the path -> remove it and re-add.
keep_worktree_state() { # PATH CANDIDATE -> match|other|nohead|absent
    git -C "$repository" worktree list --porcelain | awk -v path="$1" -v cand="$2" '
        $0 == "worktree " path { found = 1; next }
        found && /^HEAD / { print ($2 == cand) ? "match" : "other"; found = 0; next }
        found && /^$/ { print "nohead"; found = 0 }
        END { if (found) print "nohead" }'
}
for keep_name in "${prune_keep_names[@]}"; do
    keep_path=$repository/.worktrees/$keep_name
    keep_state=$(keep_worktree_state "$keep_path" "$candidate") ||
        die 'keep-worktree-list-failed'
    if [ "$keep_state" = match ]; then
        keep_worktrees+=("$keep_path")
        continue
    fi
    if [ -e "$keep_path" ] || [ -n "$keep_state" ]; then
        git -C "$repository" worktree remove --force "$keep_path" >/dev/null 2>&1 || true
        rm -rf -- "$keep_path" || die "keep-worktree-failed:$keep_name"
    fi
    git -C "$repository" worktree add --detach --quiet "$keep_path" "$candidate" ||
        die 'keep-worktree-failed'
    keep_worktrees+=("$keep_path")
done
cleanup() {
    # The logs are scratch on every path. The summary is scratch only until
    # the hand-over point below: after it, the printed path must stay valid
    # for auto-release, so a successful run leaves it in place.
    rm -f -- "$parity_log" "$gate_log"
    if [ "$summary_preserved" -eq 0 ]; then
        rm -f -- "$summary_file"
    fi
    for keep_path in "${keep_worktrees[@]}"; do
        git -C "$repository" worktree remove --force "$keep_path" >/dev/null 2>&1 || true
    done
}
trap cleanup EXIT

# ---- 1. Build the Linux release binary from the candidate on the build host.
sync_copy() {
    local out
    out=$(bash "$scripts/remote-check.sh" --sync "$copy_name" 2>/dev/null) ||
        die 'linux-sync-failed'
    [ -n "$out" ] || die 'linux-sync-empty'
    case $out in '~/'* | /*) ;; *) die "linux-sync-bad-path:$out" ;; esac
    case $out in *[!A-Za-z0-9._/~+-]*) die "linux-sync-bad-path:$out" ;; esac
    printf '%s\n' "$out"
}
remote_dir=$(sync_copy)
# remote-check prints a ~/-relative host path. Turn it into an absolute one so
# the six PARITY_* values survive systemd-run's quoting and reach parity_check
# as real paths on the build host.
host_home=$(ssh "$host" 'printf "%s" "$HOME"') || die 'host-home-failed'
[ -n "$host_home" ] || die 'host-home-empty'
HOME_BASIS=$host_home
remote_abs=${remote_dir/#\~/$host_home}
data_abs=${data_dir/#\~/$host_home}
binary=$remote_abs/target/release/robin

build_linux() { # SHA
    local sha=$1
    ssh "$host" bash -s <<EOF
set -euo pipefail
cd -- "$remote_abs"
# SCCACHE_DISABLE=1 keeps provenance local to this tree; LIBCLANG_PATH and the
# linker are inherited from the pinned devShell, and Cargo's target dir is the
# copy's own (no --target-dir, no CARGO_TARGET_DIR).
export SCCACHE_DISABLE=1
nix develop --command cargo build --locked --release --no-default-features \
    --features release -p robin_app --bin robin
bin="$binary"
[ -x "\$bin" ] || { printf 'release-evidence: no binary at \$bin\n' >&2; exit 1; }
rendered=\$("\$bin" --version)
case "\$rendered" in
    *$sha*) printf 'release-evidence: linux --version %s\n' "\$rendered" >&2 ;;
    *) printf 'release-evidence: linux binary reports %s, expected $sha\n' "\$rendered" >&2; exit 1 ;;
esac
EOF
}
if ! build_linux "$short" >"$gate_log" 2>&1; then
    cat -- "$gate_log" >&2
    die 'linux-build-failed'
fi

# ---- Narrow lane: one case only. The build above is shared with the full
# run; everything below it (corpus re-record, Windows exe, parity-cross,
# full release gate, note commit) is the full run's. Here the same binary
# drives the one row through the e2e runner's `--only`, and the verdict
# lines carry `case=<ID>` so a consumer cannot mistake a single row for
# full evidence.
if [ -n "$case_id" ]; then
    case_short=${candidate:0:12}
    case_evidence=${ROBIN_E2E_EVIDENCE:-"~/e2e-gate/case-$case_id-$case_short"}
    case_evidence=$(expand_evidence "$case_evidence")
    case_checkout=${ROBIN_RELEASE_CHECKOUT_DIR:-"~/build/robin/e2e"}
    case $case_checkout in '~/'* | /*) ;; *) die "checkout-bad-path:$case_checkout" ;; esac
    case $case_checkout in *[!A-Za-z0-9._/~+-]*) die "checkout-bad-path:$case_checkout" ;; esac
    if ! bash "$scripts/remote-check.sh" --sync e2e >/dev/null 2>&1; then
        die 'e2e-checkout-sync-failed'
    fi
    case_log=${TMPDIR:-/tmp}/robin-release-case-$short.log
    mkdir -p -- "$summary_dir" || die 'summary-dir-create-failed'
    if ! ssh "$host" bash -s >"$case_log" 2>&1 <<EOF
set -euo pipefail
case_checkout_dir=${case_checkout/#\~/\$HOME/}
cd -- "\$case_checkout_dir"
if [ -d "$case_evidence" ] && [ -n "\$(find "$case_evidence" -mindepth 1 -maxdepth 1 -print -quit)" ]; then
    printf 'release-evidence: evidence dir %s is not empty\n' "$case_evidence" >&2
    exit 1
fi
mkdir -p -- "$case_evidence"
export ROBIN_E2E_BINARY="$binary"
export ROBINHOOD_DATA_DIR="$data_abs"
export ROBIN_E2E_EVIDENCE="$case_evidence"
export ROBIN_E2E_ONLY_CASE="$case_id"
$domain_hash_log_line
nix develop --command bash scripts/check-quality.sh multiplayer-e2e
EOF
    then
        cat -- "$case_log" >&2
        rm -f -- "$case_log"
        # Fetch whatever summary the failed run left before refusing: the
        # remote dir may be pruned by a concurrent sync, and this copy on
        # the caller host is then the only evidence that survives.
        if ssh "$host" "cat -- $case_evidence/summary.json" >"$summary_file" 2>/dev/null; then
            summary_preserved=1
        fi
        die "case-refused:$case_id"
    fi
    rm -f -- "$case_log"
    ssh "$host" "cat -- $case_evidence/summary.json" >"$summary_file" ||
        die 'summary-fetch-failed'
    case_verdict=$(jq -r --arg case_id "$case_id" '.verdicts[$case_id] // "missing"' "$summary_file" 2>/dev/null) ||
        die 'summary-unreadable'
    summary_preserved=1
    printf 'ROBIN_RELEASE_BINARY=%s\n' "$binary"
    printf 'ROBIN_RELEASE_SUMMARY=%s\n' "$summary_file"
    printf 'ROBIN_RELEASE_CANDIDATE=%s\n' "$candidate"
    printf 'VERDICT %s candidate=%s version=%s case=%s\n' \
        "$case_verdict" "$candidate" "$version" "$case_id"
    # A single-case lane is evidence only when the row says so; anything
    # else (hang/failed/refused/missing) stays a refusal for automation.
    if [ "$case_verdict" != observed ]; then
        printf 'release-evidence: case %s verdict is %s, not observed\n' \
            "$case_id" "$case_verdict" >&2
        exit 1
    fi
    exit 0
fi

# ---- 5. Release gate, summary fetch, generated note and its commit.
gate_short=${gate_candidate:0:12}
evidence=${ROBIN_E2E_EVIDENCE:-"~/e2e-gate/release-$gate_short"}
evidence=$(expand_evidence "$evidence")
# release-gate.sh runs the e2e suite in ~/build/robin/e2e on the build host.
# Provision that checkout from this exact candidate before invoking it; the
# gate itself only verifies the binary's sha, it does not create the tree.
e2e_checkout=${ROBIN_RELEASE_CHECKOUT_DIR:-"~/build/robin/e2e"}
case $e2e_checkout in '~/'* | /*) ;; *) die "checkout-bad-path:$e2e_checkout" ;; esac
case $e2e_checkout in *[!A-Za-z0-9._/~+-]*) die "checkout-bad-path:$e2e_checkout" ;; esac
if ! bash "$scripts/remote-check.sh" --sync e2e >/dev/null 2>&1; then
    die 'e2e-checkout-sync-failed'
fi
if ! ROBIN_E2E_EVIDENCE="$evidence" ROBIN_RELEASE_CHECKOUT_DIR="$e2e_checkout" \
    bash "$scripts/release-gate.sh" "$gate_candidate" "$binary" \
    >"$gate_log" 2>&1; then
    cat -- "$gate_log" >&2
    die 'release-gate-refused'
fi

mkdir -p -- "$summary_dir" || die 'summary-dir-create-failed'
ssh "$host" "cat -- $evidence/summary.json" >"$summary_file" ||
    die 'summary-fetch-failed'
jq -e '.verdict == "observed"' "$summary_file" >/dev/null 2>&1 ||
    die 'gate-verdict-not-observed'
jq -e '.verdicts.H23 == "observed"' "$summary_file" >/dev/null 2>&1 ||
    die 'gate-h23-not-observed'
expected_rows=$(
    python3 -B - "$repository/scripts/validation" <<'PY'
import json
import sys
sys.path.insert(0, sys.argv[1])
import scenario_corpus
_, scenarios = scenario_corpus.load_corpus()
rows = sorted(identifier for identifier, (_, document) in scenarios.items()
              if (document.get("proves") or {}).get("layer") == "process")
if not rows:
    print("no process-layer rows", file=sys.stderr)
    raise SystemExit(1)
print(json.dumps(rows))
PY
) || die 'gate-process-rows-unavailable'
jq -e --argjson expected "$expected_rows" \
    '. as $s | all($expected[]; . as $row | (($s.selected // []) | index($row)) != null)' \
    "$summary_file" >/dev/null 2>&1 || die 'gate-selected-incomplete'

# ---- 2. Obtain robin.exe built from the candidate and verify it under wine.
obtain_windows() { # SHA
    local sha=$1 ref=${ROBIN_RELEASE_GH_REF:-} download run_id state deadline
    # CI must build the candidate itself. --ref main built the moving tip and
    # produced an exe with the wrong sha (evidence run 8).
    [ -n "$ref" ] || ref=$candidate
    local interval=${ROBIN_RELEASE_POLL_SECS:-10} rendered exe
    command -v gh >/dev/null || die 'gh-unavailable'
    # Wine lives on the build host that replays the Windows binary; the runtime
    # only downloads the artifact and ships it there.
    ssh -n "$host" 'command -v wine >/dev/null 2>&1' || die 'wine-unavailable'
    download=$(mktemp -d "${TMPDIR:-/tmp}/robin-release-exe.XXXXXX")
    # Remember the newest dispatch that already existed. A workflow_dispatch on
    # main leaves older runs behind; taking --limit 1 immediately after our own
    # dispatch can download a stale exe built from an earlier commit. Wait for
    # a NEW id, then verify its sha below.
    previous=$(gh run list --repo "$gh_repo" --workflow native-release.yml \
        --event workflow_dispatch --limit 1 --json databaseId \
        --jq '.[0].databaseId // ""' 2>/dev/null || true)
    gh workflow run native-release.yml --repo "$gh_repo" --ref "$ref" >/dev/null ||
        die 'gh-dispatch-failed'
    deadline=$(( $(date +%s) + ${ROBIN_RELEASE_RUN_TIMEOUT:-3600} ))
    run_id=
    while [ "$(date +%s)" -lt "$deadline" ]; do
        run_id=$(gh run list --repo "$gh_repo" --workflow native-release.yml --event workflow_dispatch \
            --limit 1 --json databaseId \
            --jq '.[0].databaseId' 2>/dev/null || true)
        if [ -n "$run_id" ] && [ "$run_id" != null ] && [ "$run_id" != "$previous" ]; then
            break
        fi
        run_id=
        sleep "$interval"
    done
    [ -n "$run_id" ] || die 'gh-run-not-found'
    state=
    while [ "$(date +%s)" -lt "$deadline" ]; do
        state=$(gh run view "$run_id" --repo "$gh_repo" --json status,conclusion \
            --jq '.status + " " + (.conclusion // "")' 2>/dev/null || true)
        case $state in completed*) break ;; esac
        sleep "$interval"
    done
    case $state in completed*success*) ;; *) die "gh-run-failed:${state:-unknown}" ;; esac
    gh run download "$run_id" --repo "$gh_repo" --name robin-windows-x86_64-exe --dir "$download" ||
        die 'gh-download-failed'
    exe=$(find "$download" -type f -name robin.exe -print -quit)
    [ -n "$exe" ] || die 'windows-exe-missing'
    # The Windows exe is replayed on the build host, so verify its --version
    # there with that host's wine, not with a runtime-side wine that does not
    # exist. scp first, then ask the build host to render the banner.
    probe=$remote_abs/verify-$run_id.exe
    scp -q -- "$exe" "$host:$probe" || die 'windows-exe-scp-failed'
    # The build host is headless. wine without a DISPLAY fails with
    # "no driver could be loaded", which used to be misreported as a commit
    # mismatch. Run it under a private Xvfb and keep the banner on stdout.
    wine_out=$download/wine.out
    wine_err=$download/wine.err
    if ! ssh -n "$host" bash -s >"$wine_out" 2>"$wine_err" <<EOF2
set -e
ROBIN_PROBE='$probe' nix shell nixpkgs#xorg.xorgserver nixpkgs#xvfb-run --command \\
    bash -c 'WINEDEBUG=-all xvfb-run -a wine "\$ROBIN_PROBE" --version'
EOF2
    then
        die "wine-version-failed:$(tail -n 2 "$wine_err" | tr '\n' ' ')"
    fi
    ssh -n "$host" "rm -f -- '$probe'" || true
    rendered=$(cat -- "$wine_out")
    # An empty banner is a display/wine failure, not a commit mismatch. Name
    # it separately so the evidence does not look like a bad binary.
    if [ -z "$rendered" ] || ! printf '%s' "$rendered" | grep -q '[0-9a-f]\{12\}'; then
        die "wine-banner-empty:$(tail -n 2 "$wine_err" | tr '\n' ' ')"
    fi
    case $rendered in
        *"$sha"*) ;;
        *) die "windows-exe-commit-mismatch:$rendered" ;;
    esac
    OBTAINED_WIN_EXE=$exe
}
obtain_windows "$short"
win_exe_local=$OBTAINED_WIN_EXE
win_exe_host=$remote_abs/robin.exe
scp -q -- "$win_exe_local" "$host:$win_exe_host" || die 'windows-exe-scp-failed'

# ---- 3. Detect a stale parity corpus and re-record every stale case.
schema=$(
    sed -n 's/.*REPLAY_SCHEMA_VERSION: u32 = \([0-9][0-9]*\).*/\1/p' \
        "$corpus_schema" | head -1
)
[ -n "$schema" ] || die 'schema-version-missing'

corpus_version() { # FILE
    python3 -B - "$1" <<'PY'
import json
import sys
with open(sys.argv[1], encoding="utf-8") as handle:
    first = json.loads(handle.readline())
print(first["recording"]["version"])
PY
}

stale=0
for case_dir in "$corpus"/*/; do
    [ -d "$case_dir" ] || continue
    for rec in "$case_dir"*.rhrec.jsonl; do
        [ -f "$rec" ] || continue
        recorded_version=$(corpus_version "$rec") || die "corpus-header-unreadable:$rec"
        [ "$recorded_version" = "$schema" ] || stale=1
    done
done

if (( stale )); then
    changed=()
    for case_dir in "$corpus"/*/; do
        [ -d "$case_dir" ] || continue
        case_name=${case_dir%/}; case_name=${case_name##*/}
        needs=0
        for rec in "$case_dir"*.rhrec.jsonl; do
            [ -f "$rec" ] || continue
            [ "$(corpus_version "$rec")" = "$schema" ] || needs=1
        done
        (( needs )) || continue
        case $case_name in
            sherwood-hq-entry) mission=Sherwood; spec=$fixture_sherwood ;;
            *) die "unknown-parity-case:$case_name" ;;
        esac
        record_dir=$remote_abs/.release-evidence-record-$case_name
        ssh "$host" bash -s <<EOF
set -euo pipefail
cd -- "$remote_abs"
export ROBINHOOD_DATA_DIR=$data_abs
rm -rf -- "$record_dir"
mkdir -p -- "$record_dir"
# The recorder creates its own record/ directory; pre-creating it makes
# "create mission recording ... File exists".
# --spec stops at the frame budget with exit 3 by design; the recorder has
# already flushed a complete, replayable recording (parity_corpus/README.md).
set +e
"$binary" --headless --no-sound --mission "$mission" --spec "$spec" \
    --record "$record_dir/record"
rc=\$?
set -e
[ "\$rc" -eq 0 ] || [ "\$rc" -eq 3 ] || {
    printf 'release-evidence: recorder exited \$rc for $case_name\n' >&2
    exit 1
}
EOF
        scp -q -r -- "$host:$record_dir/record/." "$case_dir" ||
            die "corpus-copy-failed:$case_name"
        ssh "$host" "rm -rf -- '$record_dir'" || die 'corpus-cleanup-failed'
        found=0
        for rec in "$case_dir"*.rhrec.jsonl; do
            [ -f "$rec" ] || continue
            [ "$(corpus_version "$rec")" = "$schema" ] ||
                die "corpus-rerecord-schema-wrong:$rec"
            changed+=("$rec")
            found=1
        done
        [ -f "$case_dir/mission.json" ] || die "corpus-rerecord-missing-chronology:$case_name"
        changed+=("$case_dir/mission.json")
        (( found )) || die "corpus-rerecord-empty:$case_name"
    done
    (( ${#changed[@]} > 0 )) || die 'corpus-stale-but-no-cases'
    git add -- "${changed[@]}" || die 'corpus-stage-failed'
    git commit -m "validation: re-record parity corpus at replay schema $schema" \
        -- "${changed[@]}" || die 'corpus-commit-failed'
    # The corpus commit moves HEAD; the binary and the gate must name the tree
    # that is actually being released. Only the non-Rust corpus files changed,
    # so rebuilding is provenance maintenance, not a new release mechanism.
    gate_candidate=$(git rev-parse HEAD)
    gate_short=${gate_candidate:0:12}
    if ! build_linux "$gate_short" >>"$gate_log" 2>&1; then
        cat -- "$gate_log" >&2
        die 'linux-rebuild-failed'
    fi
fi

# ---- 4. Run parity-cross with all six PARITY_* variables forwarded.
if command -v runbg >/dev/null && [ -z "${ROBIN_RELEASE_FOREGROUND:-}" ]; then
    runbg_name=release-parity-$short
    runbg run "$runbg_name" -- \
        env SCCACHE_DISABLE=1 \
        PARITY_LINUX_BIN="$binary" \
        PARITY_WINDOWS_EXE="$win_exe_host" \
        PARITY_DATA_DIR="$data_abs" \
        PARITY_LINUX_DIR="$remote_abs/target/release" \
        PARITY_WINDOWS_DIR="$remote_abs" \
        PARITY_REPLAY= \
        bash "$scripts/remote-check.sh" parity-cross "$copy_name" \
        >"$parity_log" 2>&1 || die 'parity-launch-failed'
    if ! runbg wait "$runbg_name" >>"$parity_log" 2>&1; then
        runbg log "$runbg_name" >&2 || true
        die 'parity-cross-red'
    fi
    runbg log "$runbg_name" >"$parity_log" || die 'parity-log-missing'
else
    env SCCACHE_DISABLE=1 \
        PARITY_LINUX_BIN="$binary" \
        PARITY_WINDOWS_EXE="$win_exe_host" \
        PARITY_DATA_DIR="$data_abs" \
        PARITY_LINUX_DIR="$remote_abs/target/release" \
        PARITY_WINDOWS_DIR="$remote_abs" \
        PARITY_REPLAY= \
        bash "$scripts/remote-check.sh" parity-cross "$copy_name" \
        >"$parity_log" 2>&1 || {
            cat -- "$parity_log" >&2
            die 'parity-cross-red'
        }
fi
# Exit zero alone is not green: the log must show every tracked recording was
# replayed and carry none of the known red markers.
green=1
for case_dir in "$corpus"/*/; do
    [ -d "$case_dir" ] || continue
    found=0
    for rec in "$case_dir"*.rhrec.jsonl; do
        [ -f "$rec" ] || continue
        if grep -qF -- "${rec##*/}" "$parity_log"; then found=1; fi
    done
    (( found )) || green=0
done
if grep -qE 'FAIL|unsupported replay schema|hash chain|Traceback' "$parity_log"; then
    green=0
fi
(( green )) || {
    cat -- "$parity_log" >&2
    die 'parity-cross-not-green'
}

# ---- 5. Generate and commit the release note.
if ! bash "$scripts/release-notes.sh" "$summary_file" "$version" >/dev/null; then
    die 'release-notes-failed'
fi
note=docs/releases/$version.md
[ -s "$note" ] || die 'release-note-missing'
git add -- "$note" || die 'release-note-stage-failed'
git commit -m "docs: add $version release evidence" -- "$note" ||
    die 'release-note-commit-failed'
final_candidate=$(git rev-parse HEAD)

# Hand-over point: every later consumer of this script reads the summary from
# the path printed below, after this process has exited. Preserve it.
summary_preserved=1

# ---- 6. Machine-readable outputs consumed by autonomy-driver.sh.
printf 'ROBIN_RELEASE_BINARY=%s\n' "$binary"
printf 'ROBIN_RELEASE_SUMMARY=%s\n' "$summary_file"
printf 'ROBIN_RELEASE_CANDIDATE=%s\n' "$final_candidate"
printf 'VERDICT observed candidate=%s version=%s\n' "$final_candidate" "$version"
