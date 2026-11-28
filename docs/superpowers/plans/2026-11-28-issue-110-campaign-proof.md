# Issue 110 Campaign Proof Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking. At most one subagent may run at a time.

**Goal:** Prove the agent-workable campaign criteria of #49 — full-run ordering, mid-campaign rejoin, continuous hash agreement, two-session resume, and the terminal matrix — with named gate-run checks and retained exact-tree evidence.

**Architecture:** Extend the existing process driver with an imperative campaign walk that reads the host's authoritative campaign facts from `/state` and commits only the game's suggested next mission through `/command`. Add scenario rows on top of H36/H38 for rejoin, persistence and terminal decisions, and a whole-run hash-chain evaluator. No Windows seat, no dev-trigger advancement, no engine-side auto-select, and no reuse of another agent's worktree.

**Tech Stack:** Rust nightly-2026-10-21, Python 3 stdlib validation driver, `bash scripts/check-quality.sh` suites (`engine`, `client-release`, `tooling`, `multiplayer-e2e`), `scripts/remote-check.sh`, `scripts/land.sh`.

**Spec:** `docs/superpowers/specs/2026-11-22-full-campaign-coop-proof-design.md` (approach A, approved 2026-11-28) and issue #110.

**Worktree:** `.worktrees/issue-110-campaign-proof` off `fork/main`. Never touch `.worktrees/full-campaign-proof`; it holds another agent's 27 unique commits and uncommitted work.

## Global Constraints

- The driver reads `/state` and `/events`, never log text and never `/engine-dump`.
- The game publishes `complete` and `suggested_choice`; the driver never computes mission order.
- All choices are host-authoritative `PlayerCommand::CampaignSelectNextMission { mission_idx: Some(usize) }`.
- Linux host + Linux guest only; Windows cross-play and packaging are BLOCKED on a real Windows seat (#49 criterion 3, #55 phase 7).
- No dev-trigger may advance a mission. A forced result is permitted only in proof rows whose claim is the handoff, not winnability (#56).
- One `docs/DEFECTS.md` row per defect; the failing check is written before the fix and is gate-backed before `fixed`.
- `bash scripts/check-quality.sh SUITE` is the only test entry point; process rows run only on the provisioned build host with licensed data.
- Commit by pathspec; no `git add -A`, no `CARGO_TARGET_DIR`, no `git stash`, no bare `git commit`.
- Long work runs under `runbg`; land with `runbg run NAME -- bash scripts/land.sh` and confirm `git ls-remote fork refs/heads/main`.

## Review Focus

- A driver that hardcodes mission order or stops early and calls it complete — Tasks 2 and 5 pin `complete` and `suggested_choice` to the game and assert entered == suggested == committed.
- A peer reading or authoring another seat's campaign — Tasks 3 and 4 pin host-only state and event publication, and Task 4 asserts guest commands are refused.
- A reconnect at mission 1 being mislabelled as mid-campaign rejoin — Task 6 asserts `mission.count > 1` before the drop and the same index after return.
- A hash comparison that samples only per-row starts and misses a mid-run transition desync — Task 7 checks one continuous chain including transition snapshots and records the failing tick.
- A silent seat or budget expiry being reported as success — Task 8 asserts bounded waits and terminal matrix outcomes in `summary.json`, not process exit codes.

---

### Task 1: Restore the gate-backed H38 discriminator

**Files:**
- Modify: `crates/robin_engine/src/natives/tests.rs` (near `harness_mark_mission_won_yields_the_scripted_victory_command`)
- Modify: `docs/DEFECTS.md` (D11 row)

**Interfaces:**
- Consumes: the `HarnessMarkMissionWon` native and the scripted `EngineCommand::Win` path at `crates/robin_engine/src/natives/tests.rs:1141`.
- Produces: `natives::tests::harness_mark_mission_won_stamps_the_native_path_marker`, a named non-ignored engine test.

- [ ] **Step 1: Write the failing test** named `harness_mark_mission_won_stamps_the_native_path_marker`; assert the native yields the scripted win command and stamps the native-path marker the H38 corpus assertion names.
- [ ] **Step 2: Confirm RED** with the one-test recipe in `docs/TESTING.md`.
- [ ] **Step 3: Implement the missing marker at its native call site**; no H38 assertion change.
- [ ] **Step 4: Confirm GREEN**, then run the `engine` suite.
- [ ] **Step 5: Update D11** to `fixed` with the exact-tree engine gate and commit by pathspec.

### Task 2: Derive campaign choice and completion on `Campaign`

**Files:**
- Modify: `crates/robin_engine/src/campaign.rs` (near `next_mission_idx`, `accessible_mission_indices`, `achievement_envelope_complete`)
- Test: `crates/robin_engine/src/campaign.rs` test module

**Interfaces:**
- Consumes: `Campaign::next_mission_idx`, `accessible_mission_indices`, `achievement_envelope_complete(&ProfileManager)`, and the game's availability rank from `campaign_map.rs`.
- Produces: `pub fn suggested_next_mission(&self) -> Option<usize>` and `pub fn is_complete(&self, profiles: &ProfileManager) -> bool`.

- [ ] **Step 1: Write failing tests** `suggested_choice_uses_committed_index`, `suggested_choice_uses_game_rank_for_sherwood_options`, `campaign_complete_requires_the_h12_boundary`.
- [ ] **Step 2: Confirm RED** with the `engine` one-test recipe.
- [ ] **Step 3: Implement the two read-only methods**; never call the mutating `determine_next_mission`.
- [ ] **Step 4: Confirm GREEN**, then `engine` and `format`.
- [ ] **Step 5: Commit** by pathspec.

### Task 3: Publish host campaign facts on `/state`

**Files:**
- Modify: `crates/robin_rs/src/http_server/diagnostics.rs`, `crates/robin_rs/src/http_server/types.rs`, `crates/robin_rs/src/http_server/dispatch.rs`
- Test: `crates/robin_rs/src/http_server/diagnostics.rs` test module

**Interfaces:**
- Consumes: `snapshot_state(...)`; `Engine::campaign()`; Task 2's `suggested_next_mission` and `is_complete`.
- Produces: `/state.campaign` with `current_mission`, `accessible_mission_indices`, `next_mission_idx`, `suggested_choice`, `complete`, `mission_count`, `awaiting_choice`. Peers publish `null`.

- [ ] **Step 1: Write failing test** `snapshot_state_publishes_host_campaign_facts` with exact values from a fixed campaign fixture.
- [ ] **Step 2: Confirm RED.**
- [ ] **Step 3: Thread `assets` into `snapshot_state` and add the campaign object** from the host's authoritative state only.
- [ ] **Step 4: Confirm GREEN**, then `client-release`.
- [ ] **Step 5: Commit** by pathspec.

### Task 4: Emit one campaign-choice event per committed host choice

**Files:**
- Modify: `crates/robin_rs/src/observability/events.rs`, `crates/robin_rs/src/game_session/mouse_input.rs`
- Test: `crates/robin_rs/src/game_session/mouse_input.rs` test module

**Interfaces:**
- Consumes: `EventKind`; `Event::field`; the host commit site dispatching `CampaignSelectNextMission { mission_idx: Some(index) }`.
- Produces: `EventKind::CampaignChoice` with `mission_idx` and committing seat, emitted once on the host, never for a refused or proposed choice.

- [ ] **Step 1: Write failing test** `campaign_choice_event_records_mission_and_seat`.
- [ ] **Step 2: Confirm RED.**
- [ ] **Step 3: Add the event kind and emission** at the host-authoritative commit site.
- [ ] **Step 4: Confirm GREEN**, then `client-release`.
- [ ] **Step 5: Commit** by pathspec.

### Task 5: Add the imperative campaign walk and the full-run row

**Files:**
- Modify: `scripts/validation/multiplayer_e2e.py`, `scripts/validation/scenario_corpus.py`, `docs/multiplayer/HARNESS.md`
- Create: `scripts/validation/tests/test_campaign_walk.py`, `scripts/validation/scenarios/H37.json`
- Modify: `docs/DEFECTS.md` (full-campaign proof row)

**Interfaces:**
- Consumes: `/state.campaign` from Task 3; `CampaignChoice` from Task 4; `/command` dispatch; existing `resolve`, `poll`, `settle`, `judge`.
- Produces: `campaign_walk_step(state, planned_result) -> {'action': 'end_mission'|'answer_page'|'choose_next'|'done'|'error', ...}`; `--campaign-walk` driver mode; H37 binds to it.

- [ ] **Step 1: Write failing Python tests** `walk_step_ends_then_answers`, `walk_step_chooses_only_suggested_mission`, `walk_step_stops_only_on_complete`, `walk_step_reports_error_state_as_error`.
- [ ] **Step 2: Confirm RED** with `python3 -m unittest discover -s scripts/validation/tests`.
- [ ] **Step 3: Implement the pure step function**, then wire `--campaign-walk` through options, scenario run and transcript; add H37 and the HARNESS row.
- [ ] **Step 4: Confirm GREEN** with the Python tests, `scenario_corpus.py --check` and `tooling`.
- [ ] **Step 5: Commit** by pathspec.

### Task 6: Prove mid-campaign rejoin at a mission index greater than one

**Files:**
- Create: `scripts/validation/scenarios/H39.json`
- Modify: `scripts/validation/multiplayer_e2e.py`, `docs/multiplayer/HARNESS.md`
- Test: `scripts/validation/tests/test_campaign_walk.py`

**Interfaces:**
- Consumes: H37's walk step and H35's identity-based reconnect; `/state.campaign.current_mission`.
- Produces: H39 with a `rejoin` fault at `mission_index >= 2`; assertions `mission(index_before=index_after)`, `hash-equal(every=25)` after return, `log(absent=guest campaign slot write,count=0)`.

- [ ] **Step 1: Write failing tests** for the rejoin fault's staged state and its expectation.
- [ ] **Step 2: Confirm RED.**
- [ ] **Step 3: Implement the fault and evaluator**, reusing the walk's mission index rather than a hardcoded launch.
- [ ] **Step 4: Confirm GREEN** with Python tests, corpus check and one isolated process run.
- [ ] **Step 5: Commit** by pathspec.

### Task 7: Assert one continuous hash chain across the run

**Files:**
- Modify: `scripts/validation/multiplayer_e2e.py`, `scripts/validation/scenario_corpus.py`, `docs/multiplayer/HARNESS.md`
- Test: `scripts/validation/tests/test_campaign_walk.py`

**Interfaces:**
- Consumes: `samples/*.jsonl` and transition snapshot hashes from H37/H39.
- Produces: `hash-chain(every=25,include_transitions=true)` assertion carrying the first disagreeing tick in `summary.json`.

- [ ] **Step 1: Write failing evaluator tests** for a clean chain, a mid-run mismatch, and a mismatch at a transition snapshot.
- [ ] **Step 2: Confirm RED.**
- [ ] **Step 3: Implement the evaluator**; no row may pass on a per-row reset.
- [ ] **Step 4: Confirm GREEN** with Python tests and corpus check.
- [ ] **Step 5: Commit** by pathspec.

### Task 8: Prove two-session campaign resume and the terminal matrix

**Files:**
- Create: `scripts/validation/scenarios/H40.json` and terminal-row JSONs H41-H44 as needed
- Modify: `scripts/validation/multiplayer_e2e.py`, `docs/multiplayer/HARNESS.md`, `docs/DEFECTS.md`
- Test: `scripts/validation/tests/test_campaign_walk.py`

**Interfaces:**
- Consumes: H30/H36 handoff; H23-H34 terminal decisions; Task 2's campaign facts.
- Produces: H40 that stops a campaign after mission N and resumes it in a second process run with the same player assignments and no guest save; H41-H44 covering Continue, Restart, Next and Abort pressed by either seat with bounded waits.

- [ ] **Step 1: Write failing tests** for two-session resume and each missing terminal combination.
- [ ] **Step 2: Confirm RED.**
- [ ] **Step 3: Implement the scenario bindings and any bounded-wait fix**; file a DEFECTS row for each new defect before its fix.
- [ ] **Step 4: Confirm GREEN** with Python tests, corpus check and isolated process runs.
- [ ] **Step 5: Commit** by pathspec.

### Task 9: Gate, evidence and landing

- [ ] **Step 1: Build** the pinned release binary on `minipc` via `scripts/remote-check.sh client-release`.
- [ ] **Step 2: Run** one full `multiplayer-e2e` corpus at gate `--jobs 2`, no `--only`, under `runbg`.
- [ ] **Step 3: Inspect** `summary.json`, `events.jsonl` and `hashes.json` for H37-H44: complete, rejoin index, hash chain, two-session resume, terminal decisions, zero Desync/SessionFailed, bounded waits.
- [ ] **Step 4: Fix any red assertion** with a DEFECTS row and named regression first; no local rerun to hide a flake.
- [ ] **Step 5: Mark D11 and the new proof rows fixed** with exact-tree evidence, then `runbg run issue-110-land -- bash scripts/land.sh`.
- [ ] **Step 6: Confirm remote read-back**, remove the worktree and branch, and report the exact commit for the 0.9.0 release.

## Self-review

- D11, D15, rejoin, hash chain, persistence and terminal matrix each have an owning task.
- Every task ends with a testable deliverable and a pathspec commit.
- No task changes H38 assertions or `--jobs`, and no task touches the other agent's worktree.
- Windows directions, packaging and the human-played campaign remain in #49/#55/#56 and are not claimed here.
