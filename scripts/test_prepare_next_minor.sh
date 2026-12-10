#!/usr/bin/env bash
# Fixture tests for mechanical next-MINOR preparation: synthetic repo, stub notes.
set -euo pipefail
source_root=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
script=$source_root/scripts/release/prepare-next-minor.sh
work=$(mktemp -d "${TMPDIR:-/tmp}/robin-next-minor.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

export HOME=$work/home GIT_CONFIG_GLOBAL=$work/gitconfig GIT_CONFIG_NOSYSTEM=1
mkdir -p "$HOME"
git config --file "$GIT_CONFIG_GLOBAL" user.name Fixture
git config --file "$GIT_CONFIG_GLOBAL" user.email fixture@example.invalid
git config --file "$GIT_CONFIG_GLOBAL" commit.gpgsign false

repo=$work/repo
mkdir -p "$repo/docs/releases" "$repo/crates/robin_rs" "$repo/stub"
cd "$repo"
printf '[package]\nname = "robin_rs"\nversion = "0.5.0"\n' >crates/robin_rs/Cargo.toml
printf '[[package]]\nname = "unrelated"\nversion = "9.9.9"\n\n[[package]]\nname = "robin_rs"\nversion = "0.5.0"\n' >Cargo.lock
printf '{\n  "v0.5.0": {"new_features": [], "commits": ["aaaaaaaaaaaaa"]}\n}\n' >docs/releases/whats-new.json
printf '# Features\n\n- **Rotating map**: turns the map.\n' >docs/NEW_FEATURES.md
printf '# Notes\n' >docs/RELEASE_NOTES.md
cat >stub/notes <<'STUB'
#!/usr/bin/env bash
printf 'generated\n' >docs/RELEASE_NOTES.md
STUB
chmod +x stub/notes
git init --quiet -b main
git add . && git commit --quiet -m base
git tag -a v0.5.0 -m 'v0.5.0'
printf 'change\n' >feature.txt
git add feature.txt && git commit --quiet -m 'feat: landed source'

export ROBIN_RELEASE_NOTES="$repo/stub/notes"
fail=0
pass() { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1" >&2; fail=1; }

sha=$(git rev-parse --short=12 HEAD)
version=$(bash "$script" --repo "$repo" 2>"$work/err") || true
[[ "$version" == '0.6.0' ]] \
    && pass 'bump-is-minor-only' \
    || bad "bump-is-minor-only: got '$version' / $(cat "$work/err")"

grep -q 'version = "0.6.0"' crates/robin_rs/Cargo.toml \
    && grep -q 'version = "0.6.0"' Cargo.lock \
    && pass 'version-files-bumped' \
    || bad 'version-files-bumped'

grep -q '"v0.6.0"' docs/releases/whats-new.json \
    && pass 'manifest-entry-added' \
    || bad 'manifest-entry-added'

grep -q "$sha" docs/releases/whats-new.json \
    && pass 'notes-quote-landed-sources' \
    || bad "notes-quote-landed-sources: $sha absent"

git rev-parse -q --verify refs/tags/v0.6.0 >/dev/null \
    && pass 'candidate-tag-created-locally' \
    || bad 'candidate-tag-created-locally'

git show v0.6.0:docs/releases/whats-new.json | grep -q '"v0.6.0"' \
    && git show v0.6.0:docs/releases/whats-new.json | grep -q "$sha" \
    && git show v0.6.0:docs/RELEASE_NOTES.md | grep -qx 'generated' \
    && pass 'tag-tree-carries-manifest-and-notes' \
    || bad 'tag-tree-carries-manifest-and-notes'

before=$(git rev-parse HEAD; sha256sum docs/releases/whats-new.json | cut -d' ' -f1)
second=$(bash "$script" --repo "$repo" 2>/dev/null || true)
after=$(git rev-parse HEAD; sha256sum docs/releases/whats-new.json | cut -d' ' -f1)
[[ "$second" == '0.6.0' && "$before" == "$after" ]] \
    && pass 'second-run-is-no-op' \
    || bad "second-run-is-no-op: '$second' / before=$before after=$after"

# No landed source between tags: fail closed instead of inventing a release.
repo2=$work/repo2
git clone --quiet --no-local "$repo" "$repo2"
cd "$repo2"
git checkout --quiet v0.5.0
git tag -d v0.6.0 >/dev/null
set +e
out=$(bash "$script" --repo "$repo2" 2>&1)
rc=$?
set -e
[[ $rc -eq 0 && "$out" == '0.5.0' ]] \
    && pass 'already-released-is-no-op' \
    || bad "already-released-is-no-op: rc=$rc out=$out"

# A version staged ahead of the previous tag is accepted without a bump commit.
repo3=$work/repo3
mkdir -p "$repo3/docs/releases" "$repo3/crates/robin_rs"
cd "$repo3"
printf '[package]\nname = "robin_rs"\nversion = "0.5.0"\n' >crates/robin_rs/Cargo.toml
printf '[[package]]\nname = "unrelated"\nversion = "9.9.9"\n\n[[package]]\nname = "robin_rs"\nversion = "0.5.0"\n' >Cargo.lock
printf '{\n  "v0.4.0": {"new_features": [], "commits": ["aaaaaaaaaaaaa"]}\n}\n' >docs/releases/whats-new.json
printf '# Notes\n' >docs/RELEASE_NOTES.md
cat >stub-notes <<'STUB'
#!/usr/bin/env bash
printf 'generated\n' >docs/RELEASE_NOTES.md
STUB
chmod +x stub-notes
git init --quiet -b main
git add . && git commit --quiet -m base
git tag -a v0.4.0 -m v0.4.0
printf 'landed feature\n' >feature.txt
git add feature.txt && git commit --quiet -m 'feat: staged 0.5.0'
staged_sha=$(git rev-parse --short=12 HEAD)
set +e
out=$(ROBIN_RELEASE_NOTES="$repo3/stub-notes" bash "$script" --repo "$repo3" 2>"$work/staged-err")
rc=$?
set -e
[[ $rc -eq 0 && "$out" == '0.5.0' ]] \
    && git rev-parse -q --verify refs/tags/v0.5.0 >/dev/null \
    && git show v0.5.0:docs/releases/whats-new.json | grep -q "$staged_sha" \
    && git show v0.5.0:docs/RELEASE_NOTES.md | grep -qx 'generated' \
    && git diff --quiet HEAD -- docs/releases/whats-new.json docs/RELEASE_NOTES.md \
    && pass 'staged-version-is-accepted' \
    || bad "staged-version-is-accepted: rc=$rc out=$out"

# A notes failure must not leave a tag or a half-bumped tree: the run is
# rolled back whole, so fixing the notes and retrying prepares the release.
fail_notes=$work/fail-notes
cat >"$fail_notes" <<'STUB'
#!/usr/bin/env bash
printf 'notes broke\n' >&2
exit 3
STUB
chmod +x "$fail_notes"

check_failure_rollback() {
    fixture=$1 label=$2
    cd "$fixture"
    head_before=$(git rev-parse HEAD)
    notes_before=$(sha256sum docs/RELEASE_NOTES.md | cut -d' ' -f1)
    set +e
    if ROBIN_RELEASE_NOTES="$fail_notes" bash "$script" --repo "$fixture" >"$work/fail-out" 2>"$work/fail-err"; then
        failed_rc=0
    else
        failed_rc=$?
    fi
    set -e
    [[ $failed_rc -ne 0 ]] \
        && ! git rev-parse -q --verify "refs/tags/$3" >/dev/null \
        && [ "$(git rev-parse HEAD)" = "$head_before" ] \
        && [ "$(sha256sum docs/RELEASE_NOTES.md | cut -d' ' -f1)" = "$notes_before" ] \
        && git diff --quiet \
        && pass "$label-notes-failure-leaves-no-tag" \
        || bad "$label-notes-failure-leaves-no-tag: rc=$failed_rc / $(cat "$work/fail-err")"
}

repo4=$work/repo4
mkdir -p "$repo4/docs/releases" "$repo4/crates/robin_rs"
cd "$repo4"
printf '[package]\nname = "robin_rs"\nversion = "0.5.0"\n' >crates/robin_rs/Cargo.toml
printf '[[package]]\nname = "unrelated"\nversion = "9.9.9"\n\n[[package]]\nname = "robin_rs"\nversion = "0.5.0"\n' >Cargo.lock
printf '{\n  "v0.5.0": {"new_features": [], "commits": ["aaaaaaaaaaaaa"]}\n}\n' >docs/releases/whats-new.json
printf '# Notes\n' >docs/RELEASE_NOTES.md
git init --quiet -b main
git add . && git commit --quiet -m base
git tag -a v0.5.0 -m v0.5.0
printf 'landed feature\n' >feature.txt
git add feature.txt && git commit --quiet -m 'feat: landed source'
check_failure_rollback "$repo4" unstaged v0.6.0
retry=$(ROBIN_RELEASE_NOTES="$repo/stub/notes" bash "$script" --repo "$repo4" 2>/dev/null || true)
[[ "$retry" == '0.6.0' ]] \
    && git rev-parse -q --verify refs/tags/v0.6.0 >/dev/null \
    && git show v0.6.0:docs/releases/whats-new.json | grep -q '"v0.6.0"' \
    && git show v0.6.0:docs/RELEASE_NOTES.md | grep -qx 'generated' \
    && pass 'unstaged-retry-after-notes-failure' \
    || bad "unstaged-retry-after-notes-failure: '$retry'"

repo5=$work/repo5
mkdir -p "$repo5/docs/releases" "$repo5/crates/robin_rs"
cd "$repo5"
printf '[package]\nname = "robin_rs"\nversion = "0.6.0"\n' >crates/robin_rs/Cargo.toml
printf '[[package]]\nname = "unrelated"\nversion = "9.9.9"\n\n[[package]]\nname = "robin_rs"\nversion = "0.6.0"\n' >Cargo.lock
printf '{\n  "v0.5.0": {"new_features": [], "commits": ["aaaaaaaaaaaaa"]}\n}\n' >docs/releases/whats-new.json
printf '# Notes\n' >docs/RELEASE_NOTES.md
git init --quiet -b main
git add . && git commit --quiet -m base
git tag -a v0.5.0 -m v0.5.0
printf 'landed feature\n' >feature.txt
git add feature.txt && git commit --quiet -m 'feat: staged 0.6.0'
check_failure_rollback "$repo5" staged v0.6.0
retry=$(ROBIN_RELEASE_NOTES="$repo/stub/notes" bash "$script" --repo "$repo5" 2>/dev/null || true)
[[ "$retry" == '0.6.0' ]] \
    && git rev-parse -q --verify refs/tags/v0.6.0 >/dev/null \
    && git show v0.6.0:docs/releases/whats-new.json | grep -q '"v0.6.0"' \
    && git show v0.6.0:docs/RELEASE_NOTES.md | grep -qx 'generated' \
    && pass 'staged-retry-after-notes-failure' \
    || bad "staged-retry-after-notes-failure: '$retry'"

(( fail == 0 )) || exit 1
printf 'prepare-next-minor: OK\n'
