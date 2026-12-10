# Deferred work backlog

Frozen features are postponed, not abandoned. Freezing is a lifecycle decision
owned by [SESSION_FINISH.md](SESSION_FINISH.md) §"Freezing deferred work"; a
feature is frozen only if it has an entry here.

Live state — worktree, branch and last commit — is printed by
`scripts/backlog-check.sh` from `git worktree list`, `git branch --list` and
`git log -1 <branch>`. It is not copied into this file. The reasons below are
planning decisions, not live state.

Last verified: 2026-11-21

## Rotating map

- Target release: 0.5.0
- Why deferred: Frozen after 0.3.0. The rail-click architecture superseded the
  old fix, so it needs a fresh port, not a cherry-pick.
- A live worktree and branch are expected.

<!-- backlog: key=map-rotation live=yes -->

## Fighting mechanics

- Target release: later patch
- Why deferred: Postponed behind the 0.3.0 and 0.5.0 priorities; no live worktree.
- No live worktree.

<!-- backlog: key=fighting-mechanics live=no -->

## Unmerged gate guard

- Target release: later patch
- Why deferred: The guard change was not merged and waits for a later patch
  window; no live worktree.
- No live worktree.

<!-- backlog: key=gate-guard live=no -->

## HANDOVER docs

- Target release: later patch
- Why deferred: the old session-handover document is absent from the
  integration ref; reconstructing it is deferred.
- No live worktree.

<!-- backlog: key=handover-docs live=no -->

## Preserved review-remediation follow-ups (RH-028–RH-041)

Filed during the 2026-12-09 review-remediation landing (`98b8d4320`); ticket
details lived in that worktree's gitignored SDD directory and are preserved
here so they survive worktree retirement. Defect-class items also have rows
in [`DEFECTS.md`](DEFECTS.md) (D30–D34). No live worktree for any item.

- **RH-028** v96 serde-default cleanup — see D30.
- **RH-029** `probe_save_document` `Bare` naming — rename for clarity; no behavior.
- **RH-030** `DecompressedTooLarge` dead variant in persistence input — remove or wire.
- **RH-031** browser signer one key per role — see D31.
- **RH-032** whole-tree backticked-path check in the docs gate (56 known tokens) — argument-less audit must check backticks tree-wide.
- **RH-033** split `save_file.rs` (pure move, last by design).
- **RH-034** RH-027 DEFECTS row + PC-naming classification — see D32.
- **RH-036** `OriginalElementOrder` exhaustive destructure needs the hash-form (output unchanged).
- **RH-037** `EventQueueFull` Fatal diagnostic dropped on full queue — see D33.
- **RH-038** tokio unbounded bridge, host-local — see D34.
- **RH-039** thumbnail `png::Limits` aligned to the `THUMBNAIL_PNG_BYTES` artifact ceiling.
- **RH-040** `TESTING.md` lint prose corrected to the single clippy invocation.
- **RH-041** `contracts` suite added to the CI matrix (`.github/workflows/rust-quality.yml`).

<!-- backlog: key=rh-followups-028-041 live=no -->
