#!/usr/bin/env bash
# Remove build copies with no owner, and gate copies past their retention.
#
#   scripts/prune-copies.sh ROOT TTL_DAYS [KEEP_NAME ...]
#
# Runs on the build host. Interactive copies are kept when their worktree is
# still live (KEEP_NAME); gate copies have no worktree, so only their age keeps
# them. Same rule, one place, so the TTL branch has a behavioural fixture.
set -euo pipefail

(($# >= 2)) || exit 2
root=$1
ttl=$2
shift 2
keep=("$@")

cd -- "$root" 2>/dev/null || exit 0
for d in */; do
    d=${d%/}
    [[ -f $d/Cargo.toml ]] || continue
    owned=0
    for name in "${keep[@]}"; do
        [[ $d == "$name" ]] && owned=1 && break
    done
    (( owned == 1 )) && continue
    case $d in
        gate-*)
            [[ -n $(find "$d" -maxdepth 0 -mtime +"$ttl") ]] || continue
            ;;
    esac
    # A manual build bypasses remote-check.sh's locks, so its copy's name may
    # never reach a keep-list. Never delete a copy a live process is in: on
    # 2026-12-10 three cargo tests hung for 1-1.9 days after copies and
    # TMPDIRs were removed beneath them. A process counts as using the copy
    # when its cwd is the copy or an open fd names a path under it.
    in_use=0
    for proc in /proc/[0-9]*; do
        [[ -r $proc/cmdline ]] || continue
        cwd=$(readlink "$proc/cwd" 2>/dev/null) || cwd=
        case $cwd in
            "$PWD/$d"|"$PWD/$d"/*) in_use=1; break ;;
        esac
        for fd in "$proc"/fd/*; do
            [[ -e $fd ]] || continue
            target=$(readlink "$fd" 2>/dev/null) || continue
            case $target in
                "$PWD/$d"|"$PWD/$d"/*) in_use=1; break 2 ;;
            esac
        done
    done
    if (( in_use == 1 )); then
        printf 'kept %s (in use)\n' "$d" >&2
        continue
    fi
    printf 'pruned %s\n' "$d" >&2
    rm -rf -- "$d" "$d.lock"
done
