#!/usr/bin/env bash
# Fixture tests for the vacuous-run guard: a filtered cargo/nextest run that
# matched zero tests must exit non-zero with a named verdict, a real pass
# stays green, cargo's own exit code passes through, and an unfiltered
# empty suite stays green. Stub cargo on PATH and ROBIN_TEST_HOSTNAME=minipc
# (the no-local-build.sh pattern): no real cargo, no build host.
set -euo pipefail

repository=$(cd -- "$(dirname -- "$0")/../.." && pwd -P)
work=$(mktemp -d "${TMPDIR:-/tmp}/robin-vacuous-run.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/bin"
cat >"$work/bin/cargo" <<'STUB'
#!/usr/bin/env bash
case ${1:-} in
    --version | version) echo 'cargo 9.9.9-stub'; exit 0 ;;
esac
case ${STUB_SHAPE:-passing} in
    vacuous-libtest)
        printf 'running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3031 filtered out; finished in 0.00s\n' ;;
    passing)
        printf 'running 1 test\ntest stub::works ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3030 filtered out; finished in 0.00s\n' ;;
    vacuous-nextest)
        printf '    Starting 1 test across 1 binary\n────────────\n     Summary [   0.001s] 0 tests run: 0 passed, 0 skipped\n' ;;
    *) printf 'stub cargo: unknown STUB_SHAPE %s\n' "$STUB_SHAPE" >&2; exit 99 ;;
esac
exit "${STUB_CARGO_EXIT:-0}"
STUB
chmod +x "$work/bin/cargo"

pass_count=0
failures=0
pass() { printf 'ok   %s\n' "$1"; pass_count=$((pass_count + 1)); }
fail() { printf 'FAIL %s\n' "$1"; failures=$((failures + 1)); }

verdict='vacuous-run: named filter matched 0 tests'
status=0
output=

# check_quality SHAPE SUITE — the real entry point against stub cargo.
check_quality() {
    local shape=$1 suite=$2
    status=0
    output=$(ROBIN_TEST_HOSTNAME=minipc PATH="$work/bin:$PATH" STUB_SHAPE=$shape \
        bash "$repository/scripts/check-quality.sh" "$suite" 2>&1) || status=$?
}

# helper SHAPE [CARGO_EXIT] -- ARGS... — scripts/vacuous-run.sh run ARGS...
helper() {
    local shape=$1 cargo_exit=$2
    shift 2
    [ "$1" = -- ] && shift
    status=0
    output=$(PATH="$work/bin:$PATH" STUB_SHAPE=$shape STUB_CARGO_EXIT=$cargo_exit \
        bash "$repository/scripts/vacuous-run.sh" "$@" 2>&1) || status=$?
}

# --- filtered suites: a vacuous run fails, cargo output stays visible -------
for suite in gpu host scripting-llvm; do
    check_quality vacuous-libtest "$suite"
    if (( status != 0 )) && [[ $output == *"$verdict"* ]] && [[ $output == *'running 0 tests'* ]]; then
        pass "$suite: a filtered vacuous run fails with the verdict, cargo output kept"
    else
        fail "$suite vacuous: rc=$status output: $output"
    fi
done

# --- filtered suites: a real pass stays green -------------------------------
check_quality passing scripting-llvm
if (( status == 0 )) && [[ $output != *"$verdict"* ]]; then
    pass 'scripting-llvm: a filtered real pass exits 0 with no verdict'
else
    fail "scripting-llvm passing: rc=$status output: $output"
fi

check_quality passing gpu
if (( status == 0 )) && [[ $output == *'1 passed'* ]] && [[ $output != *"$verdict"* ]]; then
    pass 'gpu: a filtered 1-passed run exits 0 with no verdict'
else
    fail "gpu passing: rc=$status output: $output"
fi

# --- unfiltered whole suite: a legitimately empty run stays green -----------
check_quality vacuous-libtest core
if (( status == 0 )) && [[ $output != *"$verdict"* ]]; then
    pass 'core: an unfiltered empty run stays green (no vacuous check)'
else
    fail "core unfiltered empty: rc=$status output: $output"
fi

# --- the helper directly: libtest and nextest shapes ------------------------
helper vacuous-libtest 0 -- run cargo test stub::works -- --exact
if (( status == 1 )) && [[ $output == *"$verdict"* ]] && [[ $output == *'running 0 tests'* ]]; then
    pass 'helper run: a vacuous libtest run exits 1 with the verdict'
else
    fail "helper vacuous libtest: rc=$status output: $output"
fi

helper vacuous-nextest 0 -- run cargo nextest run -E 'test(stub)'
if (( status == 1 )) && [[ $output == *"$verdict"* ]]; then
    pass 'helper run: a vacuous nextest run exits 1 with the verdict'
else
    fail "helper vacuous nextest: rc=$status output: $output"
fi

helper passing 0 -- run cargo test stub::works -- --exact
if (( status == 0 )) && [[ $output == *'1 passed'* ]] && [[ $output != *"$verdict"* ]]; then
    pass 'helper run: a real pass exits 0 with no verdict'
else
    fail "helper passing: rc=$status output: $output"
fi

# --- cargo's own failure passes through when the run is non-vacuous ---------
helper passing 101 -- run cargo test stub::works -- --exact
if (( status == 101 )) && [[ $output != *"$verdict"* ]]; then
    pass 'helper run: cargo exit 101 passes through on a non-vacuous failure'
else
    fail "helper exit passthrough: rc=$status output: $output"
fi

# --- check mode over log files ----------------------------------------------
printf 'running 0 tests\ntest result: ok. 0 passed; 0 failed\n' >"$work/vacuous.log"
printf 'running 1 test\ntest result: ok. 1 passed; 0 failed\n' >"$work/passing.log"
# A multi-binary log legitimately carries "running 0 tests" for binaries the
# filter did not select; any positive shape clears the whole run.
printf 'running 0 tests\ntest result: ok. 0 passed; 0 failed\nrunning 1 test\ntest result: ok. 1 passed; 0 failed\n' >"$work/mixed.log"

status=0
output=$(bash "$repository/scripts/vacuous-run.sh" check "$work/vacuous.log" 2>&1) || status=$?
if (( status == 1 )) && [[ $output == *"$verdict"* ]]; then
    pass 'helper check: a vacuous log exits 1 with the verdict'
else
    fail "helper check vacuous: rc=$status output: $output"
fi

for name in passing mixed; do
    status=0
    output=$(bash "$repository/scripts/vacuous-run.sh" check "$work/$name.log" 2>&1) || status=$?
    if (( status == 0 )) && [[ $output != *"$verdict"* ]]; then
        pass "helper check: a $name log exits 0 with no verdict"
    else
        fail "helper check $name: rc=$status output: $output"
    fi
done

printf '\n%s checks passed, %s failed\n' "$pass_count" "$failures"
(( failures == 0 ))
