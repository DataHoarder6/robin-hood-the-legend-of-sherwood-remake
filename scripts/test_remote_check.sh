#!/usr/bin/env bash
# Two overlapping remote-check invocations on ONE copy name must never swap
# the tree a running suite is reading. No build host is involved: ssh, rsync,
# the git push into the copy, nix and the slot wrapper are stubbed locally, and
# a fixture suite reads its tree token twice around a sleep. A sync that lands
# between those two reads is the race this file refuses.
set -euo pipefail

source_root=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
work=$(mktemp -d "${TMPDIR:-/tmp}/robin-remote-check.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

# ssh is stubbed to run locally, so the idle-poweroff scope marker must land in
# a writable fixture dir rather than the production /var/lib path.
export ROBIN_BUILD_SCOPE_DIR=$work/scope.d
export FIXTURE_SSH_LOG=$work/ssh-calls
: >"$FIXTURE_SSH_LOG"

export HOME=$work/home
export GIT_CONFIG_GLOBAL=$work/gitconfig
export GIT_CONFIG_NOSYSTEM=1
mkdir -p "$HOME"
git config --file "$GIT_CONFIG_GLOBAL" user.name Fixture
git config --file "$GIT_CONFIG_GLOBAL" user.email fixture@example.invalid
git config --file "$GIT_CONFIG_GLOBAL" init.defaultBranch main
git config --file "$GIT_CONFIG_GLOBAL" commit.gpgsign false

real_git=$(command -v git)
stubs=$work/stubs
mkdir -p "$stubs"

# ssh runs the remote bash here, under the same HOME the copy path expands into.
cat >"$stubs/ssh" <<'STUB'
#!/usr/bin/env bash
while [[ $# -gt 0 ]]; do
    case $1 in
        -o) shift 2 ;;
        -*) shift ;;
        *) break ;;
    esac
done
host=$1; shift
printf '%s\n' "$*" >>"$FIXTURE_SSH_LOG"
if [[ $* == 'bash -s' ]]; then
    # Keep the exact heredoc body the outer remote-check rendered (variables
    # expanded, remote-side `\$` escaped) so the fixture can syntax-check the
    # generated script, not the source that produced it.
    if [[ -n ${FIXTURE_RENDERED:-} ]]; then
        rendered=$FIXTURE_RENDERED/rendered-$$.sh
        cat > "$rendered"
        exec bash -s < "$rendered"
    fi
    exec bash -s
fi
exec bash -c "$*"
STUB

# rsync copies the source into the emulated copy, delayed so a second sync
# lands while the first invocation's suite is still reading its tree.
cat >"$stubs/rsync" <<'STUB'
#!/usr/bin/env bash
args=("$@")
src=${args[${#args[@]}-2]}
dest=${args[${#args[@]}-1]}
dest=${dest#*:}
dest=${dest/#\~/$HOME}
sleep 0.3
mkdir -p "$dest"
cp -a "$src"/. "$dest"/
STUB

# The real remote-check pushes this checkout into the copy's .git. Emulate it
# with one empty commit and the ref the remote script then reads.
cat >"$stubs/git" <<'STUB'
#!/usr/bin/env bash
if [[ ${3:-} == push ]]; then
    target=${6#*:}
    target=${target%/.git}
    target=${target/#\~/$HOME}
    mkdir -p "$target"
    (
        cd -- "$target"
        git init -q -b main . 2>/dev/null || true
        git commit -q --allow-empty -m fixture 2>/dev/null || true
        git update-ref refs/robin/check HEAD
    )
    exit 0
fi
exec "$REAL_GIT" "$@"
STUB

cat >"$stubs/nix" <<'STUB'
#!/usr/bin/env bash
while [[ $# -gt 0 && ${1:-} != --command ]]; do shift; done
[[ ${1:-} == --command ]] && shift
exec "$@"
STUB

cat >"$stubs/systemd-inhibit" <<'STUB'
#!/usr/bin/env bash
while [[ ${1:-} == --* ]]; do shift; done
exec "$@"
STUB

# systemd-run and systemctl are stubbed so the rendered gate's scope
# lifecycle can be observed without a user manager: systemd-run records
# the unit it was asked to create and then execs its payload (the fixture
# suite); systemctl records every stop request. The disconnect fixture
# below delivers SIGHUP to the outer remote shell and asserts the trap
# stopped the scope unit before removing the gate TMPDIR.
cat >"$stubs/systemd-run" <<'STUB'
#!/usr/bin/env bash
unit=
while [[ $# -gt 0 ]]; do
    case $1 in
        --unit=*) unit=${1#--unit=} ;;
        --unit) shift; unit=${1:-} ;;
        --scope) ;;
        -p) shift ;;
        -*) ;;
        *) break ;;
    esac
    shift
done
printf '%s\n' "$unit" >>"$FIXTURE_SCOPE_LOG"
exec "$@"
STUB

cat >"$stubs/systemctl" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$FIXTURE_SYSTEMCTL_LOG"
exit 0
STUB

cat >"$stubs/df" <<'STUB'
#!/usr/bin/env bash
free=${FIXTURE_FREE_GB:-9999}
printf '%s\n' "$((free * 1024 * 1024 * 1024))"
STUB

# The devShell toolchain preflight runs cargo/rustc through the nix stub, so
# stub the versions too: the fixture overrides HOME and has no rustup toolchain.
for tool in cargo rustc; do
    cat >"$stubs/$tool" <<STUB
#!/usr/bin/env bash
printf '%s 1.0.0-fixture\n' '$tool'
STUB
done

for stub in ssh rsync git nix systemd-inhibit systemd-run systemctl df cargo rustc; do chmod +x "$stubs/$stub"; done
export PATH="$stubs:$PATH"
export REAL_GIT=$real_git

export FIXTURE_RESULTS=$work/results
export FIXTURE_STARTED=$work/started
export FIXTURE_RENDERED=$work/rendered
export FIXTURE_SCOPE_LOG=$work/scope-units
export FIXTURE_SYSTEMCTL_LOG=$work/systemctl-calls
mkdir -p "$FIXTURE_RENDERED"
: >"$FIXTURE_SCOPE_LOG"
: >"$FIXTURE_SYSTEMCTL_LOG"

make_repo() {
    local dir=$1 token=$2
    mkdir -p "$dir/scripts"
    cp -- "$source_root/scripts/remote-check.sh" "$dir/scripts/remote-check.sh"
    cp -- "$source_root/scripts/run-suites.sh" "$dir/scripts/run-suites.sh"
    printf '[package]\nname = "fixture"\nversion = "0.0.0"\n' >"$dir/Cargo.toml"
    printf '%s\n' "$token" >"$dir/tree-token"
    cat >"$dir/scripts/check-quality.sh" <<'SUITE'
#!/usr/bin/env bash
set -euo pipefail
if (( $# == 0 )); then
    printf 'suites: format wasm\n' >&2
    exit 2
fi
suite=$1
before=$(cat tree-token)
printf '%s\n' "$suite" >"$FIXTURE_STARTED.$suite"
printf '%s\n' "${TMPDIR:-}" >"$FIXTURE_STARTED.tmpdir"
sleep 2
after=$(cat tree-token)
if [[ $before == "$after" ]]; then
    printf 'STABLE %s %s\n' "$suite" "$before" >>"$FIXTURE_RESULTS"
else
    printf 'UNSTABLE %s %s %s\n' "$suite" "$before" "$after" >>"$FIXTURE_RESULTS"
fi
SUITE
    cat >"$dir/scripts/gate-copy-name.sh" <<'NAME'
#!/usr/bin/env bash
if [[ ${1:-} == --keep-names ]]; then
    printf 'gate-shared\ne2e\n'
    exit 0
fi
printf '%s' "${FIXTURE_COPY_NAME:-fixture-copy}"
NAME
    printf '#!/usr/bin/env bash\nshift 2\nexec "$@"\n' >"$dir/scripts/build-slot.sh"
    chmod +x "$dir/scripts/check-quality.sh" "$dir/scripts/build-slot.sh" \
        "$dir/scripts/gate-copy-name.sh" "$dir/scripts/remote-check.sh"
}

make_repo "$work/repoA" AAA
make_repo "$work/repoB" BBB

# Both invocations target the SAME copy name. A starts first; once its suite
# has read the tree, B syncs a different token into that copy.
(cd "$work/repoA" && bash scripts/remote-check.sh format race-copy) &
a_pid=$!
for _attempt in $(seq 100); do
    [ -e "$FIXTURE_STARTED.format" ] && break
    sleep 0.05
done
(cd "$work/repoB" && bash scripts/remote-check.sh wasm race-copy) &
b_pid=$!
wait "$a_pid" "$b_pid"

results=$(sort "$FIXTURE_RESULTS")
printf '%s\n' "$results"

failures=0
for expected in 'STABLE format AAA' 'STABLE wasm BBB'; do
    if printf '%s\n' "$results" | grep -qFx "$expected"; then
        printf 'ok   %s\n' "$expected"
    else
        printf 'FAIL %s\n' "$expected"
        failures=$((failures + 1))
    fi
done

# A full build host must refuse before rsync touches the copy.
set +e
(cd "$work/repoA" && FIXTURE_FREE_GB=1 bash scripts/remote-check.sh format disk-floor) \
    >"$work/disk.out" 2>&1
disk_status=$?
set -e
if [[ $disk_status -ne 0 ]] && grep -q 'below the .* GB floor' "$work/disk.out"; then
    printf 'ok   full disk refuses the sync\n'
else
    printf 'FAIL full disk did not refuse the sync (status %s)\n' "$disk_status"
    failures=$((failures + 1))
fi

# A gate invoked directly (not through push-gate) has no ROBIN_DOCS_CHECK_PATHS.
# `${var@Q}` on an unset variable aborts under set -u while the heredoc renders.
set +e
(cd "$work/repoA" && env -u ROBIN_DOCS_CHECK_PATHS \
    bash scripts/remote-check.sh wasm docs-unset) >"$work/unset.out" 2>&1
unset_status=$?
set -e
if (( unset_status == 0 )) && ! grep -q 'unbound variable' "$work/unset.out"; then
    printf 'ok   a gate with no docs-path variable still runs\n'
else
    printf 'FAIL direct gate aborts when ROBIN_DOCS_CHECK_PATHS is unset (status %s)\n' "$unset_status"
    failures=$((failures + 1))
fi

# The process-layer e2e variables must reach the build host. A verifier that
# sets them on a direct remote-check gate used to lose them at the ssh boundary
# and fail with "Set ROBIN_E2E_BINARY".
rendered_e2e="$work/rendered-e2e"
mkdir -p "$rendered_e2e"
(
    cd "$work/repoA"
    FIXTURE_RENDERED="$rendered_e2e" \
    ROBIN_E2E_BINARY=/abs/robin \
    ROBINHOOD_DATA_DIR=/abs/data \
    ROBIN_E2E_EVIDENCE=/abs/evidence \
        bash scripts/remote-check.sh wasm e2e-env
) >"$work/e2e.out" 2>&1
if grep -qh "ROBIN_E2E_BINARY=.*'/abs/robin'" "$rendered_e2e"/rendered-*.sh \
    && grep -qh "ROBINHOOD_DATA_DIR=.*'/abs/data'" "$rendered_e2e"/rendered-*.sh; then
    printf 'ok   e2e binary and data reach the rendered gate\n'
else
    printf 'FAIL rendered gate drops ROBIN_E2E_BINARY or ROBINHOOD_DATA_DIR\n'
    failures=$((failures + 1))
fi

# Cross-OS parity variables must reach the build host in BOTH gate shapes.
# check-quality.sh parity-cross hard-fails on the first three when ssh drops
# them; the last three change which binary layout and corpus are checked.
parity_env=(
    PARITY_LINUX_BIN=/abs/linux-robin
    PARITY_WINDOWS_EXE=/abs/robin.exe
    PARITY_DATA_DIR=/abs/game-data
    PARITY_LINUX_DIR=/abs/linux-dir
    PARITY_WINDOWS_DIR=/abs/windows-dir
    PARITY_REPLAY=/abs/extra.rhrec.jsonl
)
for shape in multi single; do
    rendered_parity="$work/rendered-parity-$shape"
    mkdir -p "$rendered_parity"
    if [[ $shape == multi ]]; then
        suites=(--suites format wasm)
    else
        suites=(wasm parity-single-env)
    fi
    (
        cd "$work/repoA"
        env FIXTURE_COPY_NAME="parity-$shape-env" \
        FIXTURE_RENDERED="$rendered_parity" \
            "${parity_env[@]}" \
            bash scripts/remote-check.sh "${suites[@]}"
    ) >"$work/parity-$shape.out" 2>&1 || {
        cat "$work/parity-$shape.out" >&2
        failures=$((failures + 1))
        continue
    }
    for expected in \
        "PARITY_LINUX_BIN=.*'/abs/linux-robin'" \
        "PARITY_WINDOWS_EXE=.*'/abs/robin.exe'" \
        "PARITY_DATA_DIR=.*'/abs/game-data'" \
        "PARITY_LINUX_DIR=.*'/abs/linux-dir'" \
        "PARITY_WINDOWS_DIR=.*'/abs/windows-dir'" \
        "PARITY_REPLAY=.*'/abs/extra.rhrec.jsonl'"; do
        if grep -qh "$expected" "$rendered_parity"/rendered-*.sh; then
            printf 'ok   %s parity gate forwards %s\n' "$shape" "$expected"
        else
            printf 'FAIL %s parity gate drops %s\n' "$shape" "$expected"
            failures=$((failures + 1))
        fi
    done
done

# --prune-stale carries its own rm loop (it does not delegate to
# prune-copies.sh), so it needs the same raced-rm guard: a copy recreated
# mid-rm must warn by name and not abort the loop, exit 0 when another copy
# was pruned, and propagate a failure only when every candidate failed.
# Stub rm to fail persistently for one named copy and sleep away the retries.
prune_stubs=$work/prune-stubs
mkdir -p "$prune_stubs" \
    "$HOME/build/robin/stale-stuck" "$HOME/build/robin/stale-orphan" \
    "$HOME/build/robin/fixture-copy" "$HOME/build/robin/gate-shared"
for d in stale-stuck stale-orphan fixture-copy gate-shared; do
    : >"$HOME/build/robin/$d/Cargo.toml"
    touch -d '30 days ago' "$HOME/build/robin/$d"
done
real_rm=$(command -v rm)
{
    printf '#!/usr/bin/env bash\n'
    printf 'printf "%%s\\n" "$*" >> %q\n' "$work/prune-stale-rm.log"
    printf 'for arg in "$@"; do if [ "$arg" = stale-stuck ]; then exit 1; fi; done\n'
    printf 'exec %q "$@"\n' "$real_rm"
} >"$prune_stubs/rm"
printf '#!/usr/bin/env bash\nexit 0\n' >"$prune_stubs/sleep"
chmod +x "$prune_stubs/rm" "$prune_stubs/sleep"
: >"$work/prune-stale-rm.log"
set +e
(cd "$work/repoA" && PATH="$prune_stubs:$PATH" \
    bash scripts/remote-check.sh --prune-stale 7) >"$work/prune-stale.out" 2>&1
prune_stale_status=$?
set -e
if (( prune_stale_status == 0 )) &&
   [ -e "$HOME/build/robin/stale-stuck" ] &&
   [ ! -e "$HOME/build/robin/stale-orphan" ] &&
   [ -e "$HOME/build/robin/fixture-copy" ] &&
   [ -e "$HOME/build/robin/gate-shared" ] &&
   grep -Fq 'warning: could not prune stale-stuck after 3 attempts' "$work/prune-stale.out" &&
   grep -Fq 'pruned stale-orphan' "$work/prune-stale.out"; then
    printf 'ok   --prune-stale warns on a raced copy, prunes the rest, and exits 0\n'
else
    printf 'FAIL --prune-stale partial-failure handling wrong (status %s): %s\n' \
        "$prune_stale_status" "$(cat "$work/prune-stale.out")"
    failures=$((failures + 1))
fi
attempts=$(grep -c 'stale-stuck' "$work/prune-stale-rm.log" || true)
if [ "$attempts" = 3 ]; then
    printf 'ok   --prune-stale retries a failing rm exactly 3 times\n'
else
    printf 'FAIL --prune-stale attempted rm %s times for the stuck copy, expected 3\n' "$attempts"
    failures=$((failures + 1))
fi
: >"$work/prune-stale-rm.log"
set +e
(cd "$work/repoA" && PATH="$prune_stubs:$PATH" \
    bash scripts/remote-check.sh --prune-stale 7) >"$work/prune-stale.out" 2>&1
prune_stale_status=$?
set -e
if (( prune_stale_status != 0 )) &&
   [ -e "$HOME/build/robin/stale-stuck" ] &&
   grep -Fq 'warning: could not prune stale-stuck after 3 attempts' "$work/prune-stale.out"; then
    printf 'ok   --prune-stale exits nonzero when every candidate fails\n'
else
    printf 'FAIL --prune-stale reported success with nothing pruned (status %s): %s\n' \
        "$prune_stale_status" "$(cat "$work/prune-stale.out")"
    failures=$((failures + 1))
fi

# The copy root must have been touched after sync even though rsync copied
# files with --no-times and left the directory with an old mtime.
copy_dir="$HOME/build/robin/race-copy"
# Every heredoc remote-check rendered over ssh must be a well-formed shell
# script. `bash -n` parses the captured output, so a broken escaped variable
# or an unterminated construct in the generated text fails here rather than
# on the build host.
rendered_count=0
for script in "$FIXTURE_RENDERED"/rendered-*.sh; do
    [[ -f $script ]] || continue
    rendered_count=$((rendered_count + 1))
    if bash -n "$script" 2>"$work/syntax.err"; then
        printf 'ok   rendered heredoc %s parses\n' "$(basename "$script")"
    else
        printf 'FAIL rendered heredoc %s does not parse: %s\n' \
            "$(basename "$script")" "$(cat "$work/syntax.err")"
        failures=$((failures + 1))
    fi
done
if (( rendered_count == 0 )); then
    printf 'FAIL no remote heredocs were captured for the syntax check\n'
    failures=$((failures + 1))
fi

# The idle-poweroff scope marker is dropped before the first pre-gate ssh and
# retired on exit. A missing producer reopens the mid-rsync power-off window;
# a leaked marker pins the build host awake forever.
if grep -q 'scope.d/' "$FIXTURE_SSH_LOG"; then
    printf 'ok   idle-poweroff scope marker is created on the build host\n'
else
    printf 'FAIL remote-check never created an idle-poweroff scope marker\n'
    failures=$((failures + 1))
fi
scope_left=$(find "$ROBIN_BUILD_SCOPE_DIR" -type f 2>/dev/null | wc -l)
if (( scope_left == 0 )); then
    printf 'ok   idle-poweroff scope marker retired on exit\n'
else
    printf 'FAIL %s idle-poweroff scope markers left behind\n' "$scope_left"
    failures=$((failures + 1))
fi

# Disconnect hardening: when the client vanishes mid-gate (runbg stop,
# closed ssh), the outer remote shell takes SIGHUP and must stop the
# detached build scope before its trap deletes the gate TMPDIR. The
# fixture suite maps to `wasm` (its check-quality stub sleeps 2s), so the
# signal lands while the scope payload is still running. Assert the
# stubbed systemctl recorded a stop of the exact unit systemd-run
# created, and that the gate TMPDIR is gone afterwards.
: >"$FIXTURE_SCOPE_LOG"
: >"$FIXTURE_SYSTEMCTL_LOG"
disc_started="$work/disc-started"
disc_rendered="$work/disc-rendered"
mkdir -p "$disc_rendered"
# The stub ssh execs the rendered heredoc in-process; capture its PID via
# the rendered script's own $$ by watching for the scope unit line, then
# signal the process group of that remote-check invocation.
(
    cd "$work/repoA"
    setsid env FIXTURE_RENDERED="$disc_rendered" FIXTURE_STARTED="$disc_started" \
        bash scripts/remote-check.sh wasm disc-copy
) >"$work/disc.out" 2>&1 &
disc_pid=$!
# Wait until the suite stub has started (scope payload running).
disc_ready=
for _attempt in $(seq 200); do
    [ -e "$disc_started.wasm" ] && { disc_ready=1; break; }
    kill -0 "$disc_pid" 2>/dev/null || break
    sleep 0.05
done
if [ -n "$disc_ready" ]; then
    # SIGHUP to the whole session group models the dropped ssh: the outer
    # remote bash, not just the local wrapper, must run its trap.
    pgid=$(ps -o pgid= -p "$disc_pid" 2>/dev/null | tr -d ' ')
    if [ -n "$pgid" ]; then
        kill -HUP -- "-$pgid" 2>/dev/null || true
    fi
fi
wait "$disc_pid" 2>/dev/null || true
disc_unit=$(head -n 1 "$FIXTURE_SCOPE_LOG" 2>/dev/null || true)
if [ -n "$disc_unit" ] && grep -Fq "stop $disc_unit" "$FIXTURE_SYSTEMCTL_LOG"; then
    printf 'ok   disconnect trap stops the build scope (%s)\n' "$disc_unit"
else
    printf 'FAIL disconnect did not stop the build scope (unit=%s, systemctl log: %s)\n' \
        "${disc_unit:-none}" "$(cat "$FIXTURE_SYSTEMCTL_LOG" 2>/dev/null)"
    failures=$((failures + 1))
fi
# Scope this assertion to the disconnect fixture's own gate TMPDIR. The
# suite stub records the TMPDIR it actually received from the rendered
# gate; extracting a path from rendered text can instead pick up an
# ambient outer-gate temp dir (the landing gate's own TMPDIR, still live).
disc_gate_tmp=$(cat "$disc_started.tmpdir" 2>/dev/null || true)
if [ -n "$disc_gate_tmp" ] && [ ! -e "$disc_gate_tmp" ]; then
    printf 'ok   gate TMPDIR retired after disconnect\n'
else
    printf 'FAIL gate TMPDIR (%s) left after disconnect\n' "${disc_gate_tmp:-unresolved}"
    failures=$((failures + 1))
fi

printf '\n%s checks failed\n' "$failures"
(( failures == 0 ))
