#!/usr/bin/env bash
# Print the build-copy name for a repository or a pushed tree.
#
#   gate-copy-name.sh REPOSITORY [TREE_SHA]
#   gate-copy-name.sh --keep-names
#
# `--keep-names` prints the copy names the build-host prune timer must
# never delete, one per line: the gate copy and the release-evidence e2e
# checkout. This script is the single definition: release-evidence.sh and
# remote-check.sh derive their keep lists from it, and the hourly prune
# timer (nixos-config `robin-build-prune`, which delegates to
# `remote-check.sh --prune`) keeps exactly this set.
#
# Gates all use ONE stable copy: a tree-keyed copy gets a fresh target/ for
# every landing, so Cargo recompiles every dependency (measured sccache Rust hit
# rate 0.36%). Interactive checks use the warm pool (`pool`, resolved by
# remote-check.sh to the first free `pool-N`): a copy per worktree name started
# cold for every new worktree (60 and 16 minute builds, 2026-11-21). The copy
# lock is held from rsync through the suites, so no copy swaps trees under a
# running build, and Cargo's own freshness check reuses unchanged artifacts.
set -euo pipefail

if [[ ${1:-} == --keep-names ]]; then
    printf 'gate-shared\n'
    printf 'e2e\n'
    exit 0
fi

(($# >= 1)) || exit 2

if (($# >= 2)) && [[ -n $2 ]]; then
    printf 'gate-shared\n'
else
    printf 'pool\n'
fi
