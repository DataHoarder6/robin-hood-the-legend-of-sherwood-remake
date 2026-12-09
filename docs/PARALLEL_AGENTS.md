# Working in parallel: symptoms, rules, commands

Measured values below are printed by the command beside them, never stamped
here; the declared budgets (build slots, retries) and the gate section are
rules, not measurements.

Every trap here has cost a session real work. Each section starts with what you
see, then the rule that avoids it and the command that applies the rule.
`just doctor` checks all of them mechanically.

## "I committed on main and now main is divergent"

Rule: the shared checkout's `main` is a **read mirror** of `fork/main`; work
happens in a worktree. Never commit, merge, reset or switch branches on the
shared `main`, and leave uncommitted files there alone — they belong to whoever
is running in that checkout. `fork/main` is the integration branch; a worktree
is `git worktree add .worktrees/<name> -b <name> fork/main`.

```sh
git worktree add .worktrees/my-change -b my-change fork/main
```

`claude-worktree <name>` does the same and launches an agent in it. It forks
`main`, so run `just doctor` in the shared checkout first: a drifted or dirty
`main` would fork the drift.

## "A merged worktree is still 400 MB"

Symptom: `.worktrees/` holds every branch ever opened, the disk fills with
trees whose work already landed, and `git branch` stops telling work in
progress from history.

Rule: a worktree is retired when its branch is merged into the integration
ref, its tree is clean, it is not detached, no process runs inside it, and it is
neither the shared checkout nor the one you are running from. Everything else
is a decision — land it or abandon it — and the plan names which.

```sh
just prune-worktrees            # plan: remove/keep, with a reason per worktree
just prune-worktrees --apply    # remove the planned trees and their branches
```

## "git cherry says those commits are not upstream, but they are"

Rule: `git cherry -v fork/main main` prefixes a commit with `-` when its patch
is **already upstream** under another hash, and `+` when it is genuinely unique.
A `-` commit must not be re-landed: the change already exists, so re-landing it
duplicates it. Unique commits are the only reason to stop.

```sh
git cherry -v fork/main main
git rev-list --count fork/main..main   # commits unique to main
git rev-list --count main..fork/main   # how far main is behind
```

Recovery from a stale `main`: archive the old tip on a branch (it records what
was tested), then move `main` forward. `just reconcile-main` does exactly that
and refuses a dirty tree, a build in progress, or any unique commit.

```sh
just reconcile-main
```

By hand: `git branch archive/main-$(date +%F) main && git reset --hard fork/main`.

## "InvalidVersionHash in the replay and leaderboard tests on the build host"

Symptom: 27 replay/leaderboard tests fail with `InvalidVersionHash`, and the
binary's `--version` ends in `+unknown`.

Cause: a worktree's `.git` is a **file** naming
`<main-checkout>/.git/worktrees/<name>`, a path that exists only on the sender.
`rsync` copies the file, the copy has no usable repository, and the build script
stamps `unknown`.

Rule: never `rsync` a worktree to the build host. `scripts/remote-check.sh`
creates the copy directory, excludes `.git`, initialises a real repository
there, pushes this checkout's objects into it, points its `HEAD` at them and
refreshes the index before running the suite under the per-copy lock.

```sh
scripts/remote-check.sh engine
scripts/remote-check.sh --list     # copies and sizes on the build host
scripts/remote-check.sh --prune    # drop every copy but this one
```

## "A raw `nix develop --command cargo build` fills the runtime disk"

Symptom: a `runbg` job compiles a whole worktree on `oci-vm` and fills the root
disk, even though `scripts/check-quality.sh` refuses to run there. The task-3
host guard covered only that entry point; the toolchain was still open.

Rule: the refusal lives at the toolchain boundary now. The devShell installs
`scripts/cargo-runtime-guard.sh` as `cargo` ahead of the pinned toolchain. On
`oci-vm` it refuses `build`, `test`, `check` and `clippy` and points at
`scripts/remote-check.sh SUITE`; every other cargo command (`cargo run --example
…`, `cargo metadata`) and every other host exec the real cargo unchanged.
`scripts/tests/cargo-runtime-guard.sh` is the fixture; it injects the host with
`ROBIN_TEST_HOSTNAME` and uses a stub cargo, so it compiles nothing.

```sh
bash scripts/tests/cargo-runtime-guard.sh   # no cargo, no ssh, no build
scripts/remote-check.sh engine              # the only way to build from oci-vm
```

## "Every agent's gate takes an hour"

Symptom: 3–5 agents each compile the same wasm/LLVM graph; the build host runs
16 compilers on 12 cores and every gate gets slower.

Rule: gates use ONE stable copy (`gate-shared`); interactive checks take a warm
copy from the pool (`pool-1` .. `pool-$ROBIN_BUILD_SLOTS`, the first free one), so
a new worktree no longer starts from an empty `target/` (60- and 16-minute cold
builds on 2026-11-21). `--sync` alone keeps the worktree's own copy, because its
caller works in it by hand after the lock is released. Tree-keyed gate copies
were tried and removed: each new tree got
a fresh `target/`, so Cargo recompiled every dependency and sccache's Rust hit
rate was 0.36% (measured 2026-11-20). One locked copy lets Cargo reuse its own
unchanged artifacts across landings; `rsync --checksum --no-times` preserves
mtimes and `sync_worktree` purges only the crates whose sources changed. The
copy lock is held from rsync through the suites, so one copy cannot swap trees
under a running build. Each gate runs in a bounded user scope, so a killed
harness leaves no build behind. Prefer **one gate in flight** across agents:
a competing gate now queues in ticket order instead of racing for the copy
(see "Twenty gates time out on gate-shared" below). Gate copies expire after
`GATE_COPY_TTL_DAYS` (default 7).

Build slots and the gate are different budgets. `scripts/build-slot.sh`
arbitrates CPU across build copies with **2 build slots** (`ROBIN_BUILD_SLOTS`,
default 2 in `scripts/remote-check.sh`); each copy holds one for its build and
gets `nproc / held` jobs. That is two concurrent builds but still **one gate
in flight**. Slots never shard a suite: each suite runs whole on one copy, so a
slot buys parallelism across trees, not a split test run.

```sh
scripts/remote-check.sh --suites format lint  # one sync, one lock
scripts/land.sh                               # rebase, gate, push, read-back
```

`minipc` is the code default; no override is needed. Mechanics, primary
sources and the measurement checklist are in
[`docs/slop/BUILD_CACHE_AND_QUEUE.md`](slop/BUILD_CACHE_AND_QUEUE.md).

## "A landing from another host replaced `gate-shared` mid-gate"

Symptom: a docs suite fails on files that were present in the source checkout.
`gate-shared` lives on `minipc`, but `remote-check.sh` takes its lock on the
calling host; two callers on different hosts never serialize on the one shared
copy, so the later tree swaps it under the earlier gate.

Rule: run every robin landing from `oci-vm`. Agents there share one lock
namespace, so the queue and the copy lock actually serialize. From any other
host, transfer the commits into an `oci-vm` worktree and call `scripts/land.sh`
there. This routes landings to one host; it adds no lock and leaves the gate
unchanged.

## "A suite failed once — I'll rerun it until it's green"

Symptom: a red suite is rerun until it happens to pass, which hides a real
regression and spends build-host time on a flake.

Rule: retries are bounded and quarantine is central. A suite gets **two retries
in CI and none locally** (CI 2, local 0) — the extra CI attempts absorb
infrastructure flake, while a local rerun would hide the failure from the gate.
The CI side is the `ci` nextest profile in `.config/nextest.toml`, selected by
`NEXTEST_PROFILE=ci` in the Rust quality workflow.
A failure that survives its budget is never rerun again: it is filed in
[the defect ledger](DEFECTS.md) with status `deferred` — the row names its
issue — until someone fixes it. Quarantine ends in a defect row, not an endless
rerun. `docs/TESTING.md` owns which suite runs where.

## "Connection refused when joining after an update"

Rule: multiplayer binds the engine commit and the wire protocol into the join.
Both seats must run the **same commit**, not "the latest build". One side
updated and the other not is a refused join, not a bug.

```sh
robin --version                    # robin <version>+<12-hex commit>
```

Compare it on every seat before a session. Building, tagging and installing the
shared build is `docs/PLAY.md`'s job; this page only fixes the invariant.

## "The Windows exe exits instantly (0xc0000005)"

Rule: Windows is built **natively with MSVC on a Windows runner**, dispatched
from CI. Never cross-build `windows-gnu`: MinGW `ld` writes TLS `SECREL32`
offsets as `HIGHLOW` relocations inside `.text`, and the exe faults before
`main`. Install the CI artifact instead of compiling.

```sh
gh run download --repo DataHoarder6/robin-hood-the-legend-of-sherwood-remake \
  --name robin-windows-x86_64-exe -D .
```

`docs/WINDOWS.md` owns the toolchain, the ATL component, the crash analysis and
the local MSVC build steps.

## "A copied Linux binary will not start on another host"

Rule: the binary is not portable; its **store closure** is. Build on one host
and copy the closure, never the file. `nix copy --to ssh://host` writes through
the receiver's daemon, which rejects paths unsigned by a trusted key — trust the
copying account (`trusted-users`) or sign with `nix store sign` and list the key.

```sh
nix build .#robin
./result/bin/robin --version       # the commit the artifact carries
nix copy --to ssh://laptop ./result
ssh laptop nix profile install /nix/store/<hash>-robin
```

`docs/NIX.md` owns the package layout, the build identity and the signing
detail.

## "nix-collect-garbage -d before the upgrade deleted my way back"

Rule: never run `nix-collect-garbage -d` on a host that is waiting for, or in
the middle of, an OS upgrade. `-d` deletes every old generation, and the old
generations **are** the rollback path. Delete by age instead; `-d` is only
acceptable after the new system has booted and been verified.

```sh
nix-collect-garbage --delete-older-than 14d
```

## "target/ is filling the disk"

One checkout plus worktrees is the right shape; a second full source copy made
to get a parallel build is not. Measure before acting:

```sh
du -sh target/ target/debug/incremental
```

Rule: prune `target/debug/incremental` before deleting a whole `target`, and
delete a whole `target` only when nothing cheaper is left. Each checkout owns
its `target/`; `CARGO_TARGET_DIR` is never redirected.

Levers, cheapest first:

```sh
rm -rf target/debug/incremental          # in every checkout holding one
scripts/remote-check.sh --prune-stale 7  # copies nothing has written to for a week
nix-collect-garbage --delete-older-than 14d
rm -rf target                            # last: a full rebuild follows
```

`just doctor` reports both sizes and fails when free disk drops below the floor
(default 15 GiB, `DOCTOR_MIN_FREE_GIB`).

## "The format gate says rustfmt is missing, so I used --no-verify"

Rule: rustfmt **is** available — it ships with the toolchain `rust-toolchain.toml`
pins — and `cargo fmt --all -- --check` is a real gate. Believing otherwise led
to `--no-verify` commits that failed CI later. The pre-commit hook formats only
the `.rs` files the commit touches; skipping it hides a whole-tree failure
instead of avoiding it. Never commit with `--no-verify`.

```sh
bash scripts/check-quality.sh format   # cargo fmt --all -- --check
```

## The checker

`just doctor` (or `scripts/doctor.sh`) is read-only and prints a report with a
`fix:` line per finding. It exits non-zero only for states that bite:

| Check | Fails when |
| --- | --- |
| `main-dirty` | `main` is checked out with uncommitted paths |
| `main-drift` | `main` differs from the integration ref (reports behind count, and how many of its commits are already upstream) |
| `build-running` | a compiler or build driver has a working directory inside this checkout |
| `archive-unique` | an `archive/*` branch holds commits the integration ref does not have |
| `detached-unique` | a detached `HEAD` holds commits no branch or remote contains |
| `disk-low` | free space is below the floor |
| `target-size`, `archive-duplicate`, `worktree-stale`, `upstream-drift`, `no-integration-ref` | reported, never fatal |

`worktree-stale` is the one finding with a command of its own: `just
prune-worktrees` acts on it, `doctor` only reports it. `upstream-drift` counts
what `fork/main` is behind `origin/main` — the fork is worth rebasing only
while its own delta is small, and the note is where that stops being a
surprise.

`--quiet` prints only failures, for a CI or manual gate. The repo's
`.githooks/pre-push` does not call it on purpose: a dirty shared checkout is a
local work state, not a reason to refuse someone else's push. Without
`fork/main`, `origin/main` or a branch upstream the drift check is reported as
skipped rather than failing.

Recipes: `just doctor`, `just reconcile-main`, `just check SUITE`
(`scripts/check-quality.sh` suites; `tooling` is the fixture-free one).

The gate copy builds with Cargo incremental and without sccache (an empty
`RUSTC_WRAPPER`); pool copies keep sccache with `CARGO_INCREMENTAL=0`. Never
set `SCCACHE_ALLOW_INCREMENTAL`: it broke a landing gate. See
[ADR 0013](adr/0013-gate-incremental-without-sccache.md).

The shared gate copy lives in `~/build/robin-gate/`, outside the `~/build/robin/`
root that every `--prune` scans. No agent's prune can delete a gate's cwd
mid-build, and the shared copy is also explicitly skipped by the prune guards.

## Landings are a FIFO queue

`scripts/land.sh` admits one landing at a time: a ticket per caller under
`$XDG_STATE_HOME/robin-land-queue/tickets`, ordered by arrival, and a lock held
from admission through the remote read-back. No agent can rebase or push while
another's gate is proving a tree — the merge-queue pattern that replaces
racing retries on a busy integration branch. Queue position is printed while
waiting; `ROBIN_LAND_QUEUE_WAIT_SECS` (default 7200) bounds it, and a killed
holder's ticket is reaped by its PID. `bash scripts/test_land.sh` covers FIFO
admission, the named timeout, and stale-ticket reaping.

## "Twenty gates time out on gate-shared"

Symptom: twenty agents start gates together; nineteen queue on the shared copy
lock in no particular order and most hit the two-hour `flock` bound with no
line saying where they are.

Rule: `gate-shared` admission is a FIFO ticket queue under
`$XDG_STATE_HOME/robin-remote-check/queue/<host>-gate-shared`, the same shape as
the landing and slot queues. A caller tries the local lock only when its ticket
is first, and logs `remote-check: waiting in gate copy queue (k/n) for
gate-shared` while it waits. `ROBIN_GATE_QUEUE_WAIT_SECS` (default 7200, two
hours) bounds the wait and names itself in the timeout message; a killed
caller's ticket is reaped by its deadline or owner PID. The build host's own
per-copy `flock` still serialises the suites against writers from other
machines. The default `ROBIN_BUILD_SLOTS` is 2. On 2026-11-21 the minipc ran at
load 14–20 on 12 cores with 3 slots plus a multiplayer e2e test; dropping the
default to 2 gives each held build 6 jobs and leaves at most two compiler trees
running at once. It is a tunable (`ROBIN_BUILD_SLOTS=x`), not a measured optimum.
Gates are still serialized by `gate-shared`, so this changes only interactive
per-worktree checks; gate throughput is bounded by the one gate copy, not slots.
`scripts/build-status.sh` prints the local gate-shared waiters beside the
per-host slot queue depth.

```sh
bash scripts/tests/gate-shared-fifo.sh   # FIFO order, queue position, timeout
```
