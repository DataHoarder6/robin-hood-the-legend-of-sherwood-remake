#!/usr/bin/env bash
# Vacuous-run guard: a filtered cargo/nextest run that matched zero tests is
# a failing command, not a green one.
#
#   bash scripts/vacuous-run.sh run CMD [ARG...]   # run CMD, tee output to a log
#   bash scripts/vacuous-run.sh check FILE...      # scan existing logs
#
# `run` streams CMD's output live through tee to a per-run log under
# ${TMPDIR:-/tmp} (prints `vacuous-run: log: <path>` to stderr), then checks
# the log. On a vacuous shape it prints `vacuous-run: named filter matched
# 0 tests` to stderr and exits 1; otherwise it exits with CMD's own code.
# `check` applies the same shape test to existing files and prints the same
# verdict; it exists for the runners that already captured output
# (run-suites.sh, gate-lanes.sh), which scan for the verdict line instead.
#
# Vacuous = a zero shape (`running 0 tests`, `test result: ok. 0 passed`,
# nextest's `0 tests run:` or `no tests to run`) and no positive shape in
# the same log. The positive-shape guard keeps a multi-binary log green:
# binaries the filter did not select legitimately print `running 0 tests`
# beside the binary that ran the named test. Only call this for runs that
# were given a filter; an unfiltered empty suite is not vacuous.
set -uo pipefail

verdict='vacuous-run: named filter matched 0 tests'

zero_shape='running 0 tests|test result: ok\. 0 passed|(^|[^0-9])0 tests run:|no tests to run'
positive_shape='running [1-9]|test result: (ok|FAILED)\. [1-9]|(^|[^0-9])[1-9][0-9]* tests run:'

is_vacuous() { # FILE...
    grep -Eq "$zero_shape" "$@" || return 1
    grep -Eq "$positive_shape" "$@" && return 1
    return 0
}

case ${1:-} in
    run)
        shift
        (( $# > 0 )) || { printf 'vacuous-run: usage: vacuous-run.sh run CMD [ARG...]\n' >&2; exit 2; }
        log=$(mktemp "${TMPDIR:-/tmp}/robin-vacuous.XXXXXX")
        printf 'vacuous-run: log: %s\n' "$log" >&2
        status=0
        "$@" 2>&1 | tee "$log" || status=${PIPESTATUS[0]}
        if is_vacuous "$log"; then
            printf '%s\n' "$verdict" >&2
            exit 1
        fi
        exit "$status"
        ;;
    check)
        shift
        (( $# > 0 )) || { printf 'vacuous-run: usage: vacuous-run.sh check FILE...\n' >&2; exit 2; }
        for file in "$@"; do
            [ -f "$file" ] || { printf 'vacuous-run: no such log: %s\n' "$file" >&2; exit 2; }
        done
        if is_vacuous "$@"; then
            printf '%s\n' "$verdict" >&2
            exit 1
        fi
        ;;
    *)
        printf 'usage: bash scripts/vacuous-run.sh run CMD [ARG...] | check FILE...\n' >&2
        exit 2
        ;;
esac
