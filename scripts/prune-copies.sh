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

# A copy can be recreated while rm is walking it (a sync or build starting
# mid-delete lands a fresh file, and rm then dies with "Directory not
# empty"). Under `set -e` that one raced copy used to abort the whole prune
# and fail the service, leaving every later copy unpruned until the next
# hourly run. Retry the removal a few times, then warn by name and move on
# to the next copy instead of aborting the loop.
#
# Exit policy: a run that pruned at least one copy still exits 0 even if a
# raced copy survived its retries — the next hourly run retries it, and
# failing the service for a transient race hid real progress and made the
# timer look broken. It exits 1 only when candidates existed, every one of
# them failed, and nothing was pruned: then the prune made no progress at
# all and the failure is persistent, not a race.
pruned_count=0
failed_count=0
remove_copy() {
    local attempt
    for attempt in 1 2 3; do
        if rm -rf -- "$1" "$1.lock"; then
            return 0
        fi
        if (( attempt < 3 )); then
            sleep 2
        fi
    done
    return 1
}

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
    if remove_copy "$d"; then
        printf 'pruned %s\n' "$d" >&2
        pruned_count=$((pruned_count + 1))
    else
        printf 'warning: could not prune %s after 3 attempts; continuing\n' "$d" >&2
        failed_count=$((failed_count + 1))
    fi
done

if (( failed_count > 0 && pruned_count == 0 )); then
    printf 'warning: prune failed for %s candidate(s); no copies pruned\n' "$failed_count" >&2
    exit 1
fi
