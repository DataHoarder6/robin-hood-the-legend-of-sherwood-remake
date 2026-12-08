---
name: rollback-timeline
description: "Formal check of the mission timeline's checkpoint/journal invariants (RewindBuffer, TimelineHistory, SnapshotHistory) with TLC. Use when a change touches late-input splicing, checkpoint or cache invalidation, rewind/reconstruction, or snapshot anchoring in crates/robin_rs/src/rewind.rs, crates/robin_engine/src/sim_timeline.rs, or the rollback path in crates/robin_rs/src/game_session/multiplayer.rs."
---

# rollback-timeline

What it proves: every retained checkpoint or rewind-cache entry is exactly the
journal replay of its frame, so a rewind that starts from one reconstructs the
same state as replaying from the anchor. The harm it rules out: a late input
silently bypassed by a stale checkpoint or cached state, the desync class that
H38/H41 came from.

Tool: TLA+/TLC, because the property is about event order across modules
(splice, checkpoint, rewind, tick), not about one function's inputs. The model
is `scripts/verification/rollback-timeline/RollbackTimeline.tla`; it abstracts
an engine state as the command sequence applied to it, which is sound because
the simulation is deterministic.

## When to use

Use when a change touches any of:

- `crates/robin_rs/src/rewind.rs`: `RewindBuffer::{begin_frame,
  end_frame_input, seed_initial_anchor, splice_late_input, truncate_future,
  publish_reconstructed_frames, rewind_to_observe_inner}`
- `crates/robin_engine/src/sim_timeline.rs`:
  `TimelineHistory::{commit_frame_input, append_input, replace_frame_inputs}`,
  `SnapshotHistory::{remember, restore, truncate_after}`
- `crates/robin_rs/src/game_session/multiplayer.rs`: `rollback_late_inputs`,
  `rewind_from_recent_timeline_history`

## Run

```sh
cd scripts/verification/rollback-timeline
nix shell --inputs-from ../../../.. nixpkgs#tlaplus -c tlc -config RollbackTimeline.cfg RollbackTimeline.tla
```

Pass line: `Model checking completed. No error has been found.` The recorded
bounds are `Frames = 4`, `MaxPerFrame = 2`, `CacheCapacity = 2` in
`RollbackTimeline.cfg`; the run is roughly 1.1M states generated, 169k
distinct, about 25 seconds on the 2-core aarch64 runtime. Raise the bounds in
the config when a change adds a new timeline tier, and expect the state count to
grow fast.

Read every TLC result with the pstack `statechart` skill (`pstack-statechart`):
it renders an invariant violation as the shortest path in plain words.

## Real bug or modeling error

If `DerivedCanonical` fails on the unmodified model, first check whether the
code still invalidates derived state at each edit point: `splice_late_input`
truncates recent checkpoints and clears the session cache, `append_input`
truncates checkpoints after the edited frame, and `publish_reconstructed_frames`
truncates after the earliest corrected boundary. If the code changed shape, the
model action no longer describes it: update `Splice`/`Rewind` to match, then
rerun. If the code still invalidates and TLC still reports a counterexample,
that trace is a finding: report it with the trace in the code's terms.

## Proving the check is live

In a scratch copy (never the checkout), replace `Splice`'s two invalidation
lines with `/\ UNCHANGED <<checkpoints, cache>>`. TLC must then report
`Invariant DerivedCanonical is violated.` A check that has never failed proves
nothing.

## Keeping it in step

Coverage was last confirmed against the code at commit `7db093044` on
`fork/main`. Move that sync commit forward only after confirming the model
still describes the code at the new commit, and record any new abstraction gap
in the model header.
