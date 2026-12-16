#!/usr/bin/env bash
# Prepare the next MINOR release from landed sources: bump the crate versions,
# add the tag's whats-new entry, regenerate the notes, commit, then tag. The
# notes generator quotes each tag's own tree and history, so it needs a tag
# to run against: this run creates the annotated tag provisionally at HEAD,
# generates the notes, commits manifest+notes, and moves the tag there. The
# tag is never pushed in between, and on any failure this run's provisional
# tag is deleted and the touched files restored, so no tag survives on a tree
# that lacks the manifest entry or the notes section and the run retries
# cleanly. REFUSES a patch bump, a missing source, or a version that disagrees
# with the latest tag. It never moves or deletes a tag it did not create.
#
#   scripts/release/prepare-next-minor.sh [--repo DIR]
#
# stdout: the new version (e.g. 0.6.0)
set -euo pipefail

repo=$(pwd)
while (( $# )); do
    case $1 in
        --repo) repo=${2:?--repo needs a directory}; shift 2 ;;
        *) printf 'prepare-next-minor: unknown option %s\n' "$1" >&2; exit 2 ;;
    esac
done
cd -- "$repo"

fail() { printf 'prepare-next-minor: %s\n' "$1" >&2; exit 1; }

previous=$(git tag --list 'v[0-9]*.[0-9]*.[0-9]*' --sort=-v:refname | head -1)
[ -n "$previous" ] || fail 'no-previous-tag'
version=${previous#v}
IFS=. read -r major minor patch <<<"$version"
[[ "$major" =~ ^[0-9]+$ && "$minor" =~ ^[0-9]+$ && "$patch" =~ ^[0-9]+$ ]] || fail 'invalid-previous-tag'
[ "$patch" = 0 ] || fail 'previous-tag-is-not-a-minor'
next="$major.$((minor + 1)).0"
tag="v$next"

manifest=docs/releases/whats-new.json
cargo=crates/robin_rs/Cargo.toml
[ -f "$manifest" ] || fail 'no-whats-new-manifest'
[ -f "$cargo" ] || fail 'no-crate-manifest'

# A retry after a successful preparation is a no-op: HEAD carries the tag,
# the manifest entry and the version files all name the same release.
head_tag=$(git tag --points-at HEAD | grep '^v[0-9]' | sort -V | tail -1 || true)
if [ -n "$head_tag" ] &&
   grep -q "\"$head_tag\"" "$manifest" &&
   grep -q "^version = \"${head_tag#v}\"\$" "$cargo"; then
    # A matching version is not a prepared release on its own: the tagged
    # tree must also carry the manifest entry and the notes section, or this
    # no-op would bless a tag whose notes were never generated.
    git show "HEAD:docs/releases/whats-new.json" 2>/dev/null |
        grep -q "\"$head_tag\"" ||
        fail 'whats-new-manifest-entry-missing'
    git show "HEAD:docs/RELEASE_NOTES.md" 2>/dev/null |
        grep -q "^## ${head_tag}\$" ||
        fail 'release-notes-section-missing'
    printf '%s\n' "${head_tag#v}"
    exit 0
fi
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
    fail 'candidate-tag-exists-with-unprepared-tree'
fi
current=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$cargo" | head -1)
lock_version=$(awk '
    /^\[\[package\]\]/ { name = "" }
    /^name = / { gsub(/"/, "", $3); name = $3 }
    /^version = / && name == "robin_rs" { gsub(/"/, "", $3); print $3; exit }
' Cargo.lock)
case $current in
    "$version") staged=0 ;;
    "$next") staged=1 ;;
    *) fail 'version-precondition' ;;
esac
[ "$lock_version" = "$current" ] || fail 'lockfile-precondition'

mapfile -t commits < <(git log --format='%H' "$previous"..HEAD | cut -c1-12)
(( ${#commits[@]} > 0 )) || fail 'no-landed-source'

# Snapshot the files this run may touch before touching any of them, so a
# failure restores the pre-run tree exactly and the run retries cleanly.
notes_file=docs/RELEASE_NOTES.md
[ -f "$notes_file" ] || fail 'no-release-notes'
touched=("$cargo" Cargo.lock "$manifest" "$notes_file")
scratch=$(mktemp -d "${TMPDIR:-/tmp}/robin-next-minor.XXXXXX")
cleanup() {
    [ -n "${scratch:-}" ] && [ -d "$scratch" ] && rm -rf -- "$scratch"
}
rollback() {
    local rc=$?
    if [ $rc -ne 0 ]; then
        if [ -n "${provisional:-}" ] &&
           [ "$(git rev-parse --verify -q "refs/tags/$tag^{commit}" 2>/dev/null || true)" = "$base_commit" ]; then
            git tag -d "$tag" >/dev/null
        fi
        # A failure after this run's bump commit (e.g. the provisional `git
        # tag` itself, or the tag move) leaves HEAD on that commit with the
        # files reverted below: reset HEAD to the pre-run commit too, but
        # only when HEAD is exactly that one commit of ours.
        if [ -n "${bump_commit:-}" ] && [ "$(git rev-parse HEAD)" = "$bump_commit" ]; then
            git reset --hard --quiet "$base_commit" || true
        fi
        for path in "${touched[@]}"; do cp -- "$scratch/$(basename -- "$path")" "$path"; done
        git reset --quiet -- "${touched[@]}" || true
    fi
    exit $rc
}
trap 'rollback' EXIT
for path in "${touched[@]}"; do cp -- "$path" "$scratch/$(basename -- "$path")"; done

python3 -B - "$version" "$next" "$staged" "$cargo" Cargo.lock "$manifest" "${commits[@]}" <<'PY'
import json
import pathlib
import re
import sys

previous, next_version, staged, cargo_path, lock_path, manifest_path, *commits = sys.argv[1:]
if staged == "0":
    cargo_file = pathlib.Path(cargo_path)
    body = cargo_file.read_text(encoding="utf-8")
    updated, count = re.subn(
        rf'^version = "{re.escape(previous)}"$',
        f'version = "{next_version}"',
        body,
        count=1,
        flags=re.MULTILINE,
    )
    if count != 1:
        raise SystemExit(f"prepare-next-minor: could not bump {cargo_file}")
    cargo_file.write_text(updated, encoding="utf-8")

    lock_file = pathlib.Path(lock_path)
    body = lock_file.read_text(encoding="utf-8")
    updated, count = re.subn(
        rf'(\[\[package\]\]\nname = "robin_rs"\nversion = )"{re.escape(previous)}"',
        rf'\g<1>"{next_version}"',
        body,
        count=1,
    )
    if count != 1:
        raise SystemExit(f"prepare-next-minor: could not bump robin_rs in {lock_file}")
    lock_file.write_text(updated, encoding="utf-8")
manifest = json.loads(pathlib.Path(manifest_path).read_text(encoding="utf-8"))
if f"v{next_version}" in manifest:
    raise SystemExit("prepare-next-minor: manifest already names the next tag")
manifest[f"v{next_version}"] = {"new_features": [], "commits": commits}
pathlib.Path(manifest_path).write_text(
    json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
)
PY

notes=${ROBIN_RELEASE_NOTES:-$repo/scripts/release-notes.sh}
base_commit=$(git rev-parse HEAD)
git tag -a "$tag" -m "$tag"
provisional=1
bash "$notes" whats-new --repo "$repo" || fail 'notes-generation-failed'

git add -- "${touched[@]}"
if git diff --cached --quiet; then
    fail 'preparation-made-no-change'
fi
git commit --quiet -m "release: bump to $next"
bump_commit=$(git rev-parse HEAD)
git tag -f "$tag" -m "$tag" HEAD >&2
provisional=
trap - EXIT
cleanup
printf '%s\n' "$next"
