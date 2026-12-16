#!/usr/bin/env bash
# Fixture tests for scripts/release-evidence.sh. No build host, no workflow,
# no wine, no gate: ssh/scp/gh/wine/runbg and the repo helper scripts are stubbed
# locally. A real git repo supplies the candidate, the corpus and the commits.
set -euo pipefail

source_root=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
work=$(mktemp -d "${TMPDIR:-/tmp}/robin-release-evidence.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

export HOME=$work/home
# The evidence summary is a persistent hand-over (state, not tmp scratch);
# pin its root inside the fixture so nothing escapes into the real home.
export XDG_STATE_HOME=$work/state
export GIT_CONFIG_GLOBAL=$work/gitconfig
export GIT_CONFIG_NOSYSTEM=1
mkdir -p "$HOME"
git config --file "$GIT_CONFIG_GLOBAL" user.name Fixture
git config --file "$GIT_CONFIG_GLOBAL" user.email fixture@example.invalid
git config --file "$GIT_CONFIG_GLOBAL" init.defaultBranch main
git config --file "$GIT_CONFIG_GLOBAL" commit.gpgsign false

stubs=$work/stubs
mkdir -p "$stubs"

# ssh runs the remote scripts here. It serves HOME and the gate summary, and
# emulates the two heredocs release-evidence sends: the release build and the
# corpus re-record. Everything it does is observable through SSH_CALLS.
cat >"$stubs/ssh" <<'STUB'
#!/usr/bin/env bash
stdin_null=0
while [[ $# -gt 0 ]]; do
    case $1 in
        -o) shift 2 ;;
        -n) stdin_null=1; shift ;;
        -*) shift ;;
        *) break ;;
    esac
done
host=$1; shift
printf '%s host=%s args=%s\n' "$(date +%s)" "$host" "$*" >>"$SSH_CALLS"
case $* in
    printf\ *)
        printf '%s' "$HOME"
        exit 0
        ;;
    cat\ --*)
        # Serve the path actually asked for (~/... on the emulated host):
        # the full gate's summary and a narrow case's summary live at
        # different evidence dirs, and answering both from one file would
        # let a case lane read the full run's verdict.
        # The caller passes the whole remote command as one ssh argument.
        asked=${1##* }
        asked=${asked/#\~/$HOME}
        if [ -f "$asked" ]; then cat "$asked"; else cat "$FAKE_SUMMARY_FILE"; fi
        exit 0
        ;;
    rm\ -rf\ *)
        exit 0
        ;;
    wine\ *)
        printf 'robin 0.5.0+%s\n' "${FAKE_WIN_SHA:-$FAKE_CANDIDATE_SHORT}"
        exit 0
        ;;
    *ROBIN_PROBE*)
        # Headless wine runs under Xvfb via `bash -s`; render the same banner.
        printf 'robin 0.5.0+%s\n' "${FAKE_WIN_SHA:-$FAKE_CANDIDATE_SHORT}"
        exit 0
        ;;
    rm\ -f\ *)
        exit 0
        ;;
    command\ -v\ wine\ *)
        exit 0
        ;;
esac
if (( stdin_null )) && [[ $* == *'bash -s'* ]]; then
    # A real `ssh -n` reopens stdin on /dev/null, so the heredoc never crosses
    # the wire. Model that silence so a probe that brings back -n fails loudly.
    exit 0
fi
script=$FIXTURE_WORK/ssh-script.$$
cat >"$script"
printf '%s\n' '--- rendered remote script ---' >>"$SSH_CALLS"
cat "$script" >>"$SSH_CALLS"
if grep -q 'ROBIN_PROBE' "$script"; then
    if [[ -n ${FAKE_WIN_EMPTY:-} ]]; then
        printf 'nodrv_CreateWindow: no driver could be loaded\n' >&2
        exit 0
    fi
    printf 'robin 0.5.0+%s\n' "${FAKE_WIN_SHA:-$FAKE_CANDIDATE_SHORT}"
    exit 0
fi
if grep -q 'cargo build' "$script"; then
    if [[ -n ${FAKE_BUILD_FAIL:-} ]]; then
        printf 'fixture build failure\n' >&2
        exit 1
    fi
    sha=$(grep -o '\*[0-9a-f]\{12\}\*)' "$script" | head -1 | tr -d '*)')
    bin=$(sed -n 's/^bin="\(.*\)"$/\1/p' "$script" | head -1)
    mkdir -p "$(dirname "$bin")"
    printf '#!/usr/bin/env bash\nprintf "robin 0.5.0+%s\\n" "%s"\n' "$sha" "$sha" >"$bin"
    chmod +x "$bin"
    exit 0
fi
if grep -q 'ROBIN_E2E_ONLY_CASE' "$script"; then
    # The narrow lane: materialise the one row's summary where the script
    # will fetch it, exactly as the real runner leaves it.
    ev=$(sed -n 's/^export ROBIN_E2E_EVIDENCE="\(.*\)"$/\1/p' "$script" | head -1)
    row=$(sed -n 's/^export ROBIN_E2E_ONLY_CASE="\(.*\)"$/\1/p' "$script" | head -1)
    [ -n "$ev" ] && [ -n "$row" ] || { echo "stub: no case evidence/row" >&2; exit 1; }
    ev=${ev/#\~/$HOME}
    # A fresh row run writes into an empty evidence dir (the real script
    # refuses a non-empty one remotely); clear any earlier row's summary
    # at this same path so the verdict read back is this run's.
    rm -rf -- "$ev"
    mkdir -p "$ev"
    verdict=${FAKE_CASE_VERDICT:-observed}
    printf '{"suite":"multiplayer-e2e","verdict":"%s","verdicts":{"%s":"%s"},"selected":["%s"]}\n' \
        "$verdict" "$row" "$verdict" "$row" >"$ev/summary.json"
    if [[ -n ${FAKE_CASE_FAIL:-} ]]; then
        printf 'fixture case suite failure\n' >&2
        exit 1
    fi
    exit 0
fi
if grep -q -- '--record' "$script"; then
    # The heredoc is expanded by the caller, so the scratch path is literal.
    record=$(sed -n 's/^rm -rf -- "\(.*\)"$/\1/p' "$script" | head -1)
    [ -n "$record" ] || { echo "stub: no record dir" >&2; exit 1; }
    mkdir -p "$record/record"
    printf '{"recording":{"version":%s,"mission_id":"Sherwood"},"chunk":{"file":"00000000.rhrec.jsonl"}}\n' \
        "${FAKE_SCHEMA:-80}" >"$record/record/00000000.rhrec.jsonl"
    printf '{"version":1,"chunks":[{"file":"00000000.rhrec.jsonl","previous":null,"first_ordinal":0,"loaded_save":null}]}\n' \
        >"$record/record/mission.json"
    exit 0
fi
STUB

# scp maps host: paths into the emulated host home, in both directions.
cat >"$stubs/scp" <<'STUB'
#!/usr/bin/env bash
args=()
for arg in "$@"; do [[ $arg == -* ]] || args+=("$arg"); done
src=${args[${#args[@]}-2]}
dst=${args[${#args[@]}-1]}
src=${src#minipc:}; dst=${dst#minipc:}
src=${src/#\~/$HOME}; dst=${dst/#\~/$HOME}
src=${src%/.}
if [[ $dst == */ ]]; then
    mkdir -p "$dst"
    cp -a "$src"/. "$dst"/
else
    mkdir -p "$(dirname "$dst")"
    cp -a "$src" "$dst"
fi
STUB

cat >"$stubs/gh" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$GH_CALLS"
case ${1:-} in
    workflow)
        # A dispatch creates a new run id so the script never reuses the
        # previous artifact (the real failure this covers).
        if [[ ${2:-} == run ]]; then
            n=$(( ${GH_RUN_SEQ:-12345} + 1 ))
            printf '%s\n' "$n" >"$GH_RUN_SEQ_FILE"
        fi
        exit 0
        ;;
    run)
        case ${2:-} in
            list) printf '%s\n' "$(cat "$GH_RUN_SEQ_FILE" 2>/dev/null || echo 12345)" ;;
            view) printf 'completed success\n' ;;
            download)
                dir=''
                while [[ $# -gt 0 ]]; do
                    if [[ $1 == --dir ]]; then dir=$2; shift 2; else shift; fi
                done
                mkdir -p "$dir"
                printf '#!/usr/bin/env bash\n' >"$dir/robin.exe"
                chmod +x "$dir/robin.exe"
                ;;
        esac
        exit 0
        ;;
esac
STUB

cat >"$stubs/wine" <<'STUB'
#!/usr/bin/env bash
printf 'robin 0.5.0+%s\n' "${FAKE_WIN_SHA:-$FAKE_CANDIDATE_SHORT}"
STUB

# runbg really runs the wrapped command so the parity branch is exercised.
cat >"$stubs/runbg" <<'STUB'
#!/usr/bin/env bash
action=$1; name=$2; shift 2
case $action in
    run)
        while [[ $# -gt 0 && $1 != -- ]]; do shift; done
        shift
        "$@" >"$FIXTURE_WORK/runbg-$name.log" 2>&1
        printf '%s\n' "$?" >"$FIXTURE_WORK/runbg-$name.status"
        exit 0
        ;;
    wait) exit "$(cat "$FIXTURE_WORK/runbg-$name.status")" ;;
    log) cat "$FIXTURE_WORK/runbg-$name.log" ;;
esac
STUB

for stub in ssh scp gh wine runbg; do chmod +x "$stubs/$stub"; done

repo=$work/repo
mkdir -p "$repo/scripts/validation/scenarios" \
    "$repo/scripts/validation/parity_corpus/sherwood-hq-entry" \
    "$repo/crates/robin_rs" \
    "$repo/crates/robin_app/tests/fixtures" \
    "$repo/crates/robin_run_types/src"
cp -- "$source_root/scripts/release-evidence.sh" "$repo/scripts/release-evidence.sh"
cp -- "$source_root/scripts/gate-copy-name.sh" "$repo/scripts/gate-copy-name.sh"
cp -- "$source_root/scripts/validation/scenario_corpus.py" "$repo/scripts/validation/scenario_corpus.py"
printf '{}\n' >"$repo/scripts/validation/scenarios/defaults.json"
for row in H01 H23; do
    printf '{"proves":{"layer":"process"}}\n' >"$repo/scripts/validation/scenarios/$row.json"
done
printf '[package]\nname = "robin_rs"\nversion = "0.5.0"\n' >"$repo/crates/robin_rs/Cargo.toml"
printf '{}\n' >"$repo/crates/robin_app/tests/fixtures/scenario_spec_sherwood_hq.json"
printf 'pub const REPLAY_SCHEMA_VERSION: u32 = 80;\n' \
    >"$repo/crates/robin_run_types/src/lib.rs"

cat >"$repo/scripts/remote-check.sh" <<'RC'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$RC_CALLS"
if [[ ${1:-} == --sync ]]; then
    printf '~/build/robin/release-evidence-fixture\n'
    exit 0
fi
for var in PARITY_LINUX_BIN PARITY_WINDOWS_EXE PARITY_DATA_DIR \
    PARITY_LINUX_DIR PARITY_WINDOWS_DIR PARITY_REPLAY; do
    printf '%s=%s\n' "$var" "${!var-}" >>"$PARITY_CALLS"
done
[[ -n ${FAKE_PARITY_FAIL:-} ]] && exit 1
while IFS= read -r -d '' rec; do printf 'parity-cross: %s\n' "${rec##*/}"; done \
    < <(find scripts/validation/parity_corpus -name '*.rhrec.jsonl' -print0)
RC

cat >"$repo/scripts/release-gate.sh" <<'GATE'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$GATE_CALLS"
printf 'EVIDENCE=%s\n' "${ROBIN_E2E_EVIDENCE:-}" >>"$GATE_CALLS"
[[ -n ${FAKE_GATE_FAIL:-} ]] && exit 1
cat >"$FAKE_SUMMARY_FILE" <<'JSON'
{"suite":"multiplayer-e2e","layer":"process","verdict":"observed",
 "verdicts":{"H01":"observed","H23":"observed"},"selected":["H01","H23"],
 "snapshot":"0123456789ab","binary_sha256":"abc","refused":[],
 "harness_gaps":[],"elapsed_s":1,"scenarios":{"H23":{"evidence":"~/e2e/H23"}}}
JSON
printf 'release-gate: H23 observed in the full run\n'
GATE

cat >"$repo/scripts/release-notes.sh" <<'NOTES'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$NOTES_CALLS"
version=$2
mkdir -p docs/releases
printf '# %s release evidence\nGenerated from summary.json.\n' "$version" \
    >"docs/releases/$version.md"
NOTES
chmod +x "$repo/scripts/"*.sh

write_corpus() { # VERSION
    local rec=$repo/scripts/validation/parity_corpus/sherwood-hq-entry/00000000.rhrec.jsonl
    printf '{"recording":{"version":%s,"mission_id":"Sherwood"},"chunk":{"file":"00000000.rhrec.jsonl"}}\n' \
        "$1" >"$rec"
    printf '{"version":1,"chunks":[{"file":"00000000.rhrec.jsonl","previous":null,"first_ordinal":0,"loaded_save":null}]}\n' \
        >"${rec%/*}/mission.json"
}
write_corpus 78

cd -- "$repo"
git init --quiet -b main .
git add .
git commit --quiet -m base
head=$(git rev-parse HEAD)
candidate_short=${head:0:12}
cp -a -- "$repo" "$work/template"
mkdir -p "$work/no-gh-bin"
for tool in bash git jq python3 awk sed grep find head mktemp date sleep dirname cat rm mkdir tr wc sort; do
    tool_path=$(command -v "$tool") || continue
    ln -sf "$tool_path" "$work/no-gh-bin/$tool"
done
for stub in ssh scp wine runbg; do ln -sf "$stubs/$stub" "$work/no-gh-bin/$stub"; done

export SSH_CALLS=$work/ssh-calls GH_CALLS=$work/gh-calls RC_CALLS=$work/rc-calls GH_RUN_SEQ_FILE=$work/gh-run-seq
printf '12345\n' >"$GH_RUN_SEQ_FILE"
export FIXTURE_WORK=$work
export PARITY_CALLS=$work/parity-calls GATE_CALLS=$work/gate-calls NOTES_CALLS=$work/notes-calls
export FAKE_SUMMARY_FILE=$work/summary.json
export FAKE_CANDIDATE_SHORT=$candidate_short
export FAKE_SCHEMA=80
export ROBIN_BUILD_HOST=minipc
export PATH="$stubs:$PATH"

pass_count=0
failures=0
pass() { printf 'ok   %s\n' "$1"; pass_count=$((pass_count + 1)); }
fail() { printf 'FAIL %s\n' "$1"; failures=$((failures + 1)); }
expect_status() {
    if [ "$status" -eq "$1" ]; then pass "$2"; else fail "$2 (exit $status, want $1): $output"; fi
}
expect_contains() {
    case $output in *"$2"*) pass "$1" ;; *) fail "$1 (missing '$2'): $output" ;; esac
}
fixture() {
    : >"$SSH_CALLS"; : >"$GH_CALLS"; : >"$RC_CALLS"; : >"$PARITY_CALLS"
    : >"$GATE_CALLS"; : >"$NOTES_CALLS"
    unset FAKE_BUILD_FAIL FAKE_GATE_FAIL FAKE_PARITY_FAIL FAKE_WIN_SHA FAKE_CORPUS_VERSION FAKE_CASE_VERDICT FAKE_CASE_FAIL ROBIN_E2E_EVIDENCE
    printf '12345\n' >"$GH_RUN_SEQ_FILE"
    rm -rf -- "$repo"
    cp -a -- "$work/template" "$repo"
    cd -- "$repo"
    write_corpus "${1:-78}"
}
run_evidence() {
    status=0
    output=$(cd "$repo" && bash scripts/release-evidence.sh "$@" 2>&1) || status=$?
}
corpus_version() {
    python3 -B - "$1" <<'PY'
import json
import sys
with open(sys.argv[1], encoding="utf-8") as handle:
    print(json.loads(handle.readline())["recording"]["version"])
PY
}
recording=$repo/scripts/validation/parity_corpus/sherwood-hq-entry/00000000.rhrec.jsonl

# 1. Missing and non-commit candidates fail closed with a named reason.
fixture
run_evidence
expect_status 2 'no candidate is a usage error'
run_evidence not-a-commit-sha
expect_status 1 'a non-commit is refused'
expect_contains 'the reason is named' 'not-a-commit'

# 2. gh unavailable is a named refusal, never a silent skip.
fixture
real_bash=$(command -v bash)
output=$(cd "$repo" && env PATH="$work/no-gh-bin" \
    "$real_bash" scripts/release-evidence.sh "$head" 0.5.0 2>&1) || status=$?
expect_status 1 'a missing gh is refused'
expect_contains 'the capability is named' 'gh-unavailable'
export PATH="$stubs:$PATH"

# 3. Stale corpus is detected, re-recorded, committed and the release succeeds.
fixture 78
run_evidence "$head" 0.5.0
expect_status 0 'a stale corpus is repaired and the evidence succeeds'
expect_contains 'binary path is printed' 'ROBIN_RELEASE_BINARY='
expect_contains 'summary path is printed' 'ROBIN_RELEASE_SUMMARY='
expect_contains 'candidate is printed' 'ROBIN_RELEASE_CANDIDATE='
expect_contains 'verdict is printed' 'VERDICT observed'
[ "$(corpus_version "$recording")" = 80 ] && pass 'the corpus was re-recorded at schema 80' || fail 'corpus is still stale'
if git log --oneline -n 1 -- scripts/validation/parity_corpus | grep -q 're-record parity corpus at replay schema 80'; then
    pass 'the corpus commit names the schema maintenance'
else
    fail 'no clear re-record commit'
fi
if git log --name-only -1 --format= -- scripts/validation/parity_corpus |
    grep -q '00000000.rhrec.jsonl'; then
    pass 'the re-recorded corpus is committed by pathspec'
else
    fail 'the corpus files were not committed'
fi
[ -f docs/releases/0.5.0.md ] && pass 'the note was generated' || fail 'no generated note'
if git log --oneline -n 1 -- docs/releases/0.5.0.md | grep -q 'add 0.5.0 release evidence'; then
    pass 'the note is committed'
else
    fail 'the note was not committed'
fi
if grep -q "workflow run native-release.yml --repo .* --ref $head" "$GH_CALLS"; then
    pass 'the Windows build is dispatched from the candidate commit'
else
    fail 'no native-release dispatch from the candidate'
fi
if [ "$(grep -c '^PARITY_' "$PARITY_CALLS")" -eq 6 ]; then
    pass 'all six PARITY_* variables reach parity-cross'
else
    fail "only $(grep -c '^PARITY_' "$PARITY_CALLS") parity variables were forwarded"
fi
if grep -qx "PARITY_LINUX_DIR=$HOME/build/robin/release-evidence-fixture" "$PARITY_CALLS" &&
   grep -qx "PARITY_WINDOWS_DIR=$HOME/build/robin/release-evidence-fixture" "$PARITY_CALLS"; then
    pass 'parity runs from install roots that carry assets/core-datadir'
else
    fail "parity dirs do not point at the sync root: $(grep PARITY_.*_DIR "$PARITY_CALLS")"
fi
if grep -q 'SCCACHE_DISABLE=1' "$SSH_CALLS"; then
    pass 'the Linux build disables sccache'
else
    fail 'SCCACHE_DISABLE is not set for the build'
fi
# Custody: the printed summary path must still exist after this script exits,
# or autonomy-driver hands auto-release a path its EXIT trap already deleted
# and auto-release dies summary-missing. It must be a persistent evidence
# path, not a /tmp scratch file.
summary_path=$(printf '%s\n' "$output" | sed -n 's/^ROBIN_RELEASE_SUMMARY=//p' | head -1)
if [ -n "$summary_path" ] && [ -f "$summary_path" ] && jq -e '.verdict == "observed"' "$summary_path" >/dev/null 2>&1; then
    pass 'the printed summary path survives exit with the gate verdict inside'
else
    fail "summary custody lost after exit (path: ${summary_path:-missing})"
fi
# The fixture HOME lives under /tmp, so prefix alone cannot prove custody.
# The hand-over name is the discriminant: persistent evidence dir, not the
# old robin-release-summary-<sha>.json scratch file in $TMPDIR.
case $summary_path in
    */robin-release-evidence/run-"$candidate_short"/summary.json)
        pass 'the summary is handed over from the persistent evidence dir' ;;
    ${TMPDIR:-/tmp}/robin-release-summary-*.json)
        fail 'the summary is handed over from ephemeral /tmp' ;;
    '') fail 'no summary path was printed' ;;
    *) fail "unexpected summary path: $summary_path" ;;
esac
if grep -q 'nix develop --command cargo build' "$SSH_CALLS"; then
    pass 'the build uses the devShell for LIBCLANG_PATH'
else
    fail 'the build does not run inside the devShell'
fi
if grep -E '^[^#]*(--target-dir|CARGO_TARGET_DIR=)' "$SSH_CALLS" >/dev/null; then
    fail 'a target directory override leaked into the build'
else
    pass 'no target directory override'
fi

# The private build copy must have a live worktree of the same name, or the
# hourly prune deletes it mid-compile.
if grep -qF 'worktree add --detach --quiet "$keep_path" "$candidate"' "$source_root/scripts/release-evidence.sh" &&
   grep -qF 'worktree remove --force "$keep_path"' "$source_root/scripts/release-evidence.sh"; then
    pass 'evidence copy is registered with the prune keep set'
else
    fail 'evidence copy can be pruned mid-build'
fi

# 4. No double tag: release-evidence never tags or pushes a tag itself.
if [ -z "$(git tag --list 'v*')" ] && ! grep -qE 'git (tag|push)' "$SSH_CALLS"; then
    pass 'no tag or tag push is created by release-evidence'
else
    fail 'release-evidence created a tag'
fi

# 5. A refused gate names the reason and generates no note.
fixture 80
rm -f -- docs/releases/0.5.0.md
FAKE_GATE_FAIL=1 run_evidence "$head" 0.5.0
expect_status 1 'a refused gate stops the release'
expect_contains 'the gate reason is named' 'release-gate-refused'
[ -f docs/releases/0.5.0.md ] && fail 'a note was written after a refused gate' || pass 'no note after a refused gate'

# 6. A mismatched Windows exe is refused (no shipped asset from another sha).
fixture 80
FAKE_WIN_SHA=deadbeefdead run_evidence "$head" 0.5.0
expect_status 1 'a wrong-sha Windows exe is refused'
expect_contains 'the mismatch is named' 'windows-exe-commit-mismatch'

# An empty wine banner is a display failure, not a binary mismatch.
fixture 80
FAKE_WIN_EMPTY=1 run_evidence "$head" 0.5.0
expect_status 1 'an empty wine banner is refused'
expect_contains 'the empty banner is named' 'wine-banner-empty'

# 7. A red parity-cross stops the release before the gate.
fixture 80
: >"$GATE_CALLS"
FAKE_PARITY_FAIL=1 run_evidence "$head" 0.5.0
expect_status 1 'a red parity suite stops the release'
expect_contains 'the parity reason is named' 'parity-cross-red'
# The Linux gate intentionally runs before CI dispatch, so it may be present.
# What matters is that a red parity never reaches VERDICT observed or a note.
[ -f docs/releases/0.5.0.md ] && fail 'a note was written after red parity' \
    || pass 'no note after red parity'

# 8. The narrow `--case` lane: one known row builds and runs alone —
# no corpus re-record, no Windows dispatch, no parity, no full gate, no
# note — and an unknown id refuses before any build, naming the valid
# ids. The fixture corpus has H01 and H23 as its process rows.
fixture 78
: >"$GATE_CALLS"; : >"$GH_CALLS"; : >"$PARITY_CALLS"
run_evidence --case H23 "$head" 0.5.0
expect_status 0 'a known --case runs the narrow lane'
expect_contains 'the case verdict names the case' 'VERDICT observed'
expect_contains 'the case is named in the verdict' 'case=H23'
expect_contains 'the binary path is printed for the case' 'ROBIN_RELEASE_BINARY='
if [ "$(corpus_version "$recording")" = 78 ]; then
    pass 'the narrow lane skips the corpus re-record'
else
    fail 'the narrow lane re-recorded the corpus'
fi
if [ -s "$GATE_CALLS" ]; then fail 'the narrow lane ran the full release gate'; else pass 'the narrow lane skips the full release gate'; fi
if [ -s "$GH_CALLS" ]; then fail 'the narrow lane dispatched the Windows build'; else pass 'the narrow lane skips the Windows exe'; fi
if [ -s "$PARITY_CALLS" ]; then fail 'the narrow lane ran parity-cross'; else pass 'the narrow lane skips parity-cross'; fi
if grep -q 'ROBIN_E2E_ONLY_CASE="H23"' "$SSH_CALLS"; then
    pass 'the narrow lane selects exactly the named row'
else
    fail 'the narrow lane did not select the named row'
fi
[ -f docs/releases/0.5.0.md ] && fail 'the narrow lane wrote a release note' || pass 'the narrow lane writes no note'

fixture 80
: >"$SSH_CALLS"
run_evidence --case H99 "$head" 0.5.0
expect_status 1 'an unknown --case is refused'
expect_contains 'the unknown case is named' 'unknown-case:H99'
expect_contains 'the valid cases are named' 'H01'
expect_contains 'the other valid case is named' 'H23'
if grep -q 'cargo build' "$SSH_CALLS"; then
    fail 'an unknown --case still built'
else
    pass 'an unknown --case refuses before any build'
fi

fixture 80
# Export after fixture(): fixture() unsets every FAKE_* knob first.
export FAKE_CASE_VERDICT=hang
run_evidence --case H01 "$head" 0.5.0
unset FAKE_CASE_VERDICT
expect_status 1 'a non-observed case verdict is refused'
expect_contains 'the case verdict is printed' 'VERDICT hang'
expect_contains 'the case and verdict are named' 'case=H01'

# 9. LT4: the case evidence path must be expanded against the build host's
#    $HOME, never left as a quoted "~/..." the remote runner resolves
#    CWD-relative inside the synced e2e checkout (where a concurrent
#    `--sync e2e` rsync --delete destroyed the live case dir, twice).
fixture 80
run_evidence --case H23 "$head" 0.5.0
expect_status 0 'lt4: case lane succeeds with default evidence'
if grep -qE "ROBIN_E2E_EVIDENCE=\"~/|ROBIN_E2E_EVIDENCE="~/ "$SSH_CALLS"; then
    fail 'lt4: case evidence left as an unexpanded ~/ relative path'
else
    pass 'lt4: case evidence is not a bare ~/ path'
fi
if grep -qF "ROBIN_E2E_EVIDENCE=\"$HOME/e2e-gate/case-H23-$candidate_short\"" "$SSH_CALLS"; then
    pass 'lt4: case evidence expands against the build host home'
else
    fail "lt4: case evidence not expanded to host home: $(grep ROBIN_E2E_EVIDENCE "$SSH_CALLS" | head -1)"
fi
case_summary_path=$(printf '%s\n' "$output" | sed -n 's/^ROBIN_RELEASE_SUMMARY=//p' | head -1)
if [ -n "$case_summary_path" ] && [ -f "$case_summary_path" ] && jq -e '.verdicts.H23 == "observed"' "$case_summary_path" >/dev/null 2>&1; then
    pass 'lt4: case summary is copied to the caller host and survives exit'
else
    fail "lt4: case summary custody lost (path: ${case_summary_path:-missing})"
fi

# 10. LT4: evidence under a synced copy root is refused outright — no
#     expansion makes it safe there.
fixture 80
ROBIN_E2E_EVIDENCE='~/build/robin/e2e/case-H23' run_evidence --case H23 "$head" 0.5.0
expect_status 1 'lt4: evidence inside the sync root is refused'
expect_contains 'lt4: the sync-root refusal is named' 'evidence-inside-sync-root'

# 11. LT4: a failed case still fetches its summary to the caller host, so a
#     pruned remote dir cannot take the only copy with it.
fixture 80
export FAKE_CASE_FAIL=1
run_evidence --case H23 "$head" 0.5.0
unset FAKE_CASE_FAIL
expect_status 1 'lt4: a failed case is refused'
expect_contains 'lt4: the case refusal is named' 'case-refused:H23'
failed_summary=$XDG_STATE_HOME/robin-release-evidence/run-$candidate_short/summary.json
if [ -f "$failed_summary" ] && jq -e '.verdicts.H23 == "observed"' "$failed_summary" >/dev/null 2>&1; then
    pass 'lt4: failed case summary survives on the caller host'
else
    fail 'lt4: failed case summary was not fetched before refusal'
fi

# 12. LT4: the full run hands release-gate the expanded absolute evidence
#     path, not a quoted ~/ the gate would resolve inside its checkout.
fixture 78
run_evidence "$head" 0.5.0
expect_status 0 'lt4: full run succeeds'
if grep -qF "EVIDENCE=$HOME/e2e-gate/release-$candidate_short" "$GATE_CALLS"; then
    pass 'lt4: full-run evidence expands against the build host home'
else
    fail "lt4: full-run evidence not expanded: $(grep '^EVIDENCE=' "$GATE_CALLS")"
fi

# 13. LT4: stale keep-worktree registrations from a killed run (plain junk
#     dirs, the shape a restart mid-cleanup leaves behind) must not kill the
#     next run: registration clears them and proceeds.
fixture 80
mkdir -p "$repo/.worktrees/gate-shared" "$repo/.worktrees/e2e"
printf 'stale\n' >"$repo/.worktrees/gate-shared/junk.txt"
printf 'stale\n' >"$repo/.worktrees/e2e/junk.txt"
run_evidence --case H23 "$head" 0.5.0
expect_status 0 'lt4: stale keep-worktree dirs do not block the run'
if [ ! -e "$repo/.worktrees/gate-shared" ] && [ ! -e "$repo/.worktrees/e2e" ]; then
    pass 'lt4: keep worktrees are cleaned up at exit'
else
    fail 'lt4: keep worktrees left behind after exit'
fi

# 14. LT4: a keep worktree still registered (previous run died before its
#     EXIT trap) is reused and removed by this run's trap, not re-added over.
fixture 80
git worktree add --detach --quiet "$repo/.worktrees/e2e" "$head"
if git worktree list --porcelain | grep -qF "worktree $repo/.worktrees/e2e"; then
    run_evidence --case H23 "$head" 0.5.0
    expect_status 0 'lt4: registered stale keep-worktree is reused, run proceeds'
    if [ ! -e "$repo/.worktrees/e2e" ]; then
        pass 'lt4: reused keep worktree removed at exit'
    else
        fail 'lt4: reused keep worktree left behind after exit'
    fi
else
    fail 'lt4: fixture could not pre-register the e2e keep worktree'
fi

printf '\n%s checks passed, %s failed\n' "$pass_count" "$failures"
(( failures == 0 ))
