# Final-review fix wave — issue-110 campaign proof

Worktree: `/home/matt/git/robin-hood-remake/.worktrees/issue-110-campaign-proof`
Branch: `issue-110-campaign-proof` (no merge, push, or landing performed)
Commits (by pathspec):
- `e284391dc6379af636c14c4cfeb42095bf5c6343` — fix(review): final fix wave for issue-110 campaign proof (9 files)
- `be63a338aa2428b57511351478522309c31355ad` — fix(validation): bind a direct handoff to the sample that revealed it (2 files)

Final tree: `be63a338aa2428b57511351478522309c31355ad`.

## Fix wave findings

### 1. Wire/bitcode variant index (important) — fixed

`PlayerCommand::AttestMissionAchievementResults` was inserted mid-enum, shifting
the bitcode/wire indexes of every variant after it. It is now the **last** variant,
after `CampaignPurchaseSkill`, with a comment recording why. Every pre-existing
variant index is restored; no command payload or replay format was otherwise
changed. File: `crates/robin_engine/src/player_command.rs`.

### 2. Imperative walk direct handoff (important) — fixed

The live game hands off from mission 21 to mission 30 without ever publishing
`awaiting_choice`, so no `campaign_choice` event exists and H39/H40's
`campaign-choice(peers=0)` had nothing to observe. `ScenarioRun` now has one
shared `record_campaign_handoff` helper used by both the declarative step and the
imperative walk (`run_walk`, `advance_one_mission`) and by the declarative
handoff branch. The recorded entry is honest: `kind: "handoff"`, `mission_idx`
and `from_mission` read from live `/state` (never a hardcoded order),
`game_event_count: 0`, screen facts showing `awaiting_choice: false`, and the
entered mission bound from the sample that revealed the handoff (cursor fix in
the second commit). `evaluate_campaign_choice` accepts that shape with its own
strict proof and leaves the committed-choice proof unchanged. Four new/updated
Python tests cover the recording, the evaluator, the truthful rejection of a
fabricated handoff, and the trace binding. File: `scripts/validation/multiplayer_e2e.py`,
`scripts/validation/tests/test_campaign_walk.py`.

### 3. `mission_count` vs completed missions (important) — fixed

`campaign.mission_count` is the full catalogue length (63 in the live H36
evidence) while optional/mutually exclusive missions mean a complete H12 walk
enters far fewer maps. `CampaignFacts` now publishes
`completed_mission_count`, counted from missions with `MissionStatus::Won`;
`mission(count_from_campaign=true)` uses that field and refuses a sample that
does not publish it. The claim is narrowed, not made vacuous: a missing count
is a failure, and a zero count cannot satisfy the row. HARNESS documents the
limitation and both Rust JSON fixtures and the Python test helper were updated.
Files: `crates/robin_rs/src/http_server/{types,diagnostics}.rs`,
`scripts/validation/multiplayer_e2e.py`, `docs/multiplayer/HARNESS.md`.

### 4. Derived `awaiting_choice` live — confirmed and recorded honestly

Live H36 host samples (`minipc:/home/admin/h36-final-tree-e2e/H36/1/samples/host.jsonl`)
show `awaiting_choice: false` in **all 1389** samples, with `current_mission`
21 → 30 and `mission_count: 63`. The derived predicate was therefore never
asserted on a live map screen; the honest claim is the recorded direct handoff
(finding 2), not an observed `awaiting_choice: true` commit. Recorded in
`docs/multiplayer/HARNESS.md` and the D22 row of `docs/DEFECTS.md`.

### 5. First-sample non-zero `desync_count` (minor) — fixed

`_hash_chain_ticks` previously ignored a non-zero desync counter on a seat's
first sample, and a session cut/rejoin could hide later increases behind the
old cumulative value. It now attributes a first-sample non-zero count to that
sample (`unattributed_first_sample` in `observed` and a named problem in
`detail`) and treats a counter drop as the start of a new series, so later
increases remain falsifiable. Two new tests cover both cases. File:
`scripts/validation/multiplayer_e2e.py`, `scripts/validation/tests/test_campaign_walk.py`.

### 6. Dead `advance_display_clocks` (minor) — removed

`TitbitManager::advance_display_clocks` had zero callers after full hourglass
advancement replaced it; the function is deleted. `TIME_BLINK_ON` and
`DISTANCE_DOT` remain in use elsewhere in the module. File:
`crates/robin_engine/src/titbit.rs`.

### 7. D21 status (minor) — reconciled

D21's engine cause is fixed: the round-3 per-field diff isolated the out-of-band
achievement/campaign mutation, and round 4 made it a replayed
`AttestMissionAchievementResults` command with a named engine regression. The
D21 row now states that precisely, keeps its status `fixed`, and explicitly
leaves the process-level H38 observation out of scope (tracked by D22/D24).
File: `docs/DEFECTS.md`.

## D24 — investigation required before any fix

The prescribed per-field diff at frame 175 was performed from
`minipc:/home/admin/h36-final-tree-e2e/H36/1` with a temporary snapshot-decoding
diagnostic (removed after capture). Full evidence:
`docs/slop/d24-frame175-state-diff.md`.

- Client load-back at frame 175 hashes to `c6dcf7d9579ff141` — exactly the
  DESYNC local hash; the host snapshot adopted at 189 hashes to
  `dd63e159807d386d` — exactly the logged adopted hash and payload length.
- Between those states, `mission_domain.campaign` has **zero** differences,
  `mission_domain.achievements` differs only in `metrics.duration_frames`, and
  `players.seats` only in `seats[1].connected` (a resync consequence).
- The operative differences are in `orders.sequence_manager` (sequence IDs and
  live-actor entries), while both replays record identical
  `PerformOrientation` commands at frames 172–177 and the desync follows a
  one-frame rollback (174 → 175, replayed 1).
- No new out-of-band mutation was found. The host replay carries no snapshot at
  frame 175, so a same-frame diff is impossible with this evidence; a
  speculative sequence patch would repeat D21 round 2's failed attempt.

**D24 stays open.** No fix was proposed, no assertion was weakened, and the
named failing regression the row requires was not fabricated.

## Verification

All commands ran on the build host (`minipc`) in the pinned devShell, one gate
at a time on copy `issue-110-final-fix`; format was applied locally first so the
whole-tree gate would be clean.

| Check | Result |
| --- | --- |
| `engine` | 4953 passed, 94 skipped |
| `client-release` | 2819 passed, 30 skipped |
| `format` | passed |
| `tooling` | passed |
| `python3 -m unittest discover -s scripts/validation/tests -p test_campaign_walk.py` | 56 tests OK |
| `python3 scripts/validation/scenario_corpus.py --check` | 45 scenarios, 173 machine-checked assertions |

One earlier four-suite attempt (`final-fix-suites3`) failed on `format` because
two files carried pre-existing rustfmt drift; `cargo fmt --all` was applied and
the complete set was re-run green (`final-fix-suites4`). An earlier pool-copy
sync was rejected when another agent's prune removed the copy mid-push; the
retry used a dedicated named copy.

## Release binary and isolated H36

Built from the final tree with
`RUSTC_WRAPPER= nix develop --command cargo build --locked --release -p robin_app --bin robin --features robin_app/release`.

| Tree | Binary sha256 | Evidence | Verdict |
| --- | --- | --- | --- |
| `e284391dc` | `9b81de04b16d27a16d50b0edb7fbf8d2e3a3d2e9cdea6bdf202f0fbb49533627` | `minipc:/home/admin/final-fix-wave-h36/H36/1` | `observed`, exit 0, 0 DESYNC lines |
| **`be63a338a` (final)** | `c06b3364435d37b3a43b1e1535701dce76f4fd870e8a2028062347a39d990cf3` | `minipc:/home/admin/final-fix-wave-h36-final/H36/1` | **`hang`, exit 2**, 66 DESYNC log lines (33 events), 2 positive expectations unobservable |

Both used `--only H36 --jobs 1`, `--data /home/admin/Games/robin-hood/game`,
and `XDG_RUNTIME_DIR=/run/user/$(id -u) nix develop --command python3 ...`.
The first run was attempted without the devShell wrapper and exited 3 on
missing Xvfb/python-xlib prerequisites; it was re-run with the wrapper.

**Exact final verdict: `hang`.** The first (`observed`) run is a timing-dependent
pass, not a fix: the final tree reproduces the one-frame-rollback desyncs
(first at frame 250, `local=c3e7b49f636349bc host=8ac846c490f47c05`,
`last_rollback_earliest=225 target=226 replayed=1`), the same class as D24.
The handoff is recorded in both runs (`declarative_campaign_handoff 21 → 30`),
so findings 2–5 are observable; the remaining failure is D24, not the harness.

## Concerns

- D24 is not fixed and H36 is not green on the final tree. A complete H39/H40
  live proof is still owed; the imperative-handoff change is only unit/corpus
  gated here.
- The H36 verdict varies between runs (`observed` vs `hang`) with no source
  change beyond a driver-side cursor fix, confirming the one-frame rollback is
  timing-sensitive. Do not cite the `observed` run as closure.
- The `completed_mission_count` field is new: evidence from older binaries
  (including the D24 investigation root) lacks it and will now fail
  `mission(count_from_campaign=true)` by design rather than silently using the
  catalogue length.
- The temporary D24 decoding tests were removed from the tree; reproducing the
  field diff needs the method in `docs/slop/d24-frame175-state-diff.md`.
