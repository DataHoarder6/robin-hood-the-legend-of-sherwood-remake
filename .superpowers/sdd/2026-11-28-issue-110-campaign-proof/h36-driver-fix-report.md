# H36 declarative campaign-choice driver fix — report

Worktree: `/home/matt/git/robin-hood-remake/.worktrees/issue-110-campaign-proof`
Branch: `issue-110-campaign-proof` (no merge, push or land performed)

## Commits

- `db7adeaac` — declarative post-resolve `campaign-choice` step: new corpus
  field, parent inheritance, host-only validator, driver helper that reuses the
  imperative walk's `campaign_walk_step`/`commit_choice`, plus named tests and
  the HARNESS contract prose.
- `a2806f478` — `poll()` no longer lets a null-frame `/state` answer replace
  the last live sample (found by the first live run: the driver read an empty
  sample and raised "the host published no campaign facts").
- `a4e549620` — when the game hands the party directly to a new published
  mission (one accessible mission opens no Sherwood map), the step records that
  handoff instead of waiting forever for a choice. No index is computed and no
  command is invented.

## Test-first evidence

Named RED tests in `scripts/validation/tests/test_campaign_walk.py`, class
`DeclarativeCampaignChoiceTest`, before implementation:

- `test_H36_declares_a_post_resolve_host_choice_step` — `KeyError: 'campaign-choice'`
- `test_a_choice_step_is_valid_only_after_a_campaign_resolve` — invalid rows accepted
- `test_the_step_commits_the_suggestion_after_the_resolve` and
  `test_the_step_waits_for_the_suggestion_and_for_the_pages_to_close` —
  `AttributeError: ScenarioRun has no attribute commit_declarative_choice`

Named RED test for the live defect, class `PollFrameGuardTest`:
`test_a_state_without_a_frame_does_not_replace_the_last_live_sample` failed with
the null-frame record replacing the frame-45 sample. Named RED test for the
direct-handoff path:
`test_a_game_handoff_without_a_choice_satisfies_the_step` timed out until the
clock was bounded, then failed with no handoff event.

GREEN after implementation: `python3 -m unittest discover -s
scripts/validation/tests -p test_campaign_walk.py` → 52 tests, OK.
Corpus: `python3 scripts/validation/scenario_corpus.py` → 45 scenarios,
173 machine-checked assertions, OK. `bash scripts/remote-check.sh --suites
tooling` on minipc → green.

## Release binary and isolated E2E

Final tree `a4e549620` synced to `minipc:~/build/robin/issue-110-campaign-proof`
(copy name is the worktree basename), built with:

```
RUSTC_WRAPPER= nix develop --command cargo build --locked --release \
  -p robin_app --bin robin --features robin_app/release
```

Binary SHA-256 built from the final code tree (`a4e549620`, plus this report):
`dc6ff62c3cda172c914125b5555b3e884369da16eb571d533382468f602faa1c`
(saved as `minipc:/home/admin/h36-final-bin`). A rebuild after the report-only
commit changes only the build-identity commit stamp, not the engine or driver
bytes. Both were run through the same isolated H36 command below.

Isolated runs used
`XDG_RUNTIME_DIR=/run/user/$(id -u) python3 scripts/validation/multiplayer_e2e.py
--binary target/release/robin --data /home/admin/Games/robin-hood/game
--only H36 --jobs 1` (never `--campaign-walk`, never `--jobs 2`).

| Evidence | Result |
| --- | --- |
| `minipc:/home/admin/h36-driver-fix-evidence` | `failed`: null-frame sample read as "no campaign facts" (before `a2806f478`) |
| `minipc:/home/admin/h36-driver-fix-evidence2` | `hang`: no choice published (before `a4e549620`) |
| `minipc:/home/admin/h36-driver-fix-evidence3` | `hang`: same, 4 DESYNCs |
| `minipc:/home/admin/h36-driver-fix-evidence4` | `hang`: `declarative_campaign_handoff 21 -> 30` recorded at 33.8 s; 56 DESYNCs |
| `minipc:/home/admin/h36-final-attempt-{1,2,3}` | two hangs and one run interrupted when another agent's prune deleted the build copy mid-run |
| `minipc:/home/admin/h36-host-return-evidence` | probe: host-only Return gives zero DESYNC but leaves the client behind |
| `minipc:/home/admin/h36-stagger-evidence` | probe: alternating host/client Return gives zero DESYNC and both seats in mission 2, but the hash cadence still fails |
| `minipc:/home/admin/h36-final-tree-e2e` | final tree / final binary: `hang`, `declarative_campaign_handoff 21 -> 30` at 35.2 s, 42 DESYNCs, two inherited hash assertions unmet |

## What the driver fix proves, and what blocks the row

- The win, both debriefing presses and the post-resolve step now run in order.
  With the final binary the step records
  `declarative_campaign_handoff(peer=host, from_mission=21, to_mission=30)`;
  both seats' traces contain the maps `lincoln` and `Nottingham`, so
  `mission(peers=0,1,count=2)` holds (verified by evaluating the row against
  the recorded trace). `exit(running)` also holds. No `mission(count=2)`,
  `hash-equal(every=25)`, `exit(running)`, `--jobs` or dev-trigger promise was
  changed.
- The live game in this data does **not** publish `awaiting_choice` after the
  won mission. `determine_next_mission` sees one accessible mission and hands
  the party straight to `current_mission=30` (Nottingham). The step therefore
  commits the game's `suggested_choice` when Sherwood publishes one (H39 path)
  and otherwise records the game's own handoff. No mission order is hardcoded.
- H36 is **not `observed`**. Every unmodified final-tree run failed the two
  inherited `hash-equal(every=25)` assertions: either late-input DESYNCs with
  `desync_count > 0`, or a compared-frame gap (`25 -> 75`, or a reset to `0`
  at the mission transition). The staggering probe removed the DESYNCs and got
  both seats into mission 2, but the cadence oracle still reports a gap; that
  is the remaining blocker and is outside the declarative driver change.

H36 verdict: **not observed — blocked by the hash-cadence oracle / late-input
DESYNCs, not by the campaign-choice step**. This task is not marked DONE.
