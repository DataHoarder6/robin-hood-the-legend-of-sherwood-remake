# D21 / #128: per-field state diff at the frame-75 desync

This is the direct evidence that replaced the clock and sequence-ID hypotheses in round 3.
No production change in rounds 1 or 2 survived the process-level H36 check; this document
records what the snapshots actually contain.

## How the states were obtained

The load-back snapshots embedded in the client replay are native `Engine` snapshots
(`ReplaySnapshotKind::NetworkEngine`, payload = bitcode bytes). A temporary diagnostic in
`crates/robin_engine/src/engine/rollback_safe/tests.rs` parsed the JSONL replay directly
(`lb.snapshot.payload`), decoded each snapshot with `Engine::decode_native_snapshot`, and
printed `robin_util::state_hash::compute` for every top-level `EngineInner` field and for
the subfields of `mission_domain` and `players`.

Command (build host copy `issue-110-d21diag3`):

```
D21_REPLAY=/home/admin/issue110-fix-evidence/H36/H36/1/installs/peer1/replays/2026-11-29T04-54-05+02-00-230.mission/00000000.rhrec.jsonl \
RUSTC_WRAPPER= nix develop --command cargo test --locked -p robin_engine --lib \
  d21_decode_replay_snapshots_and_dump_field_hashes -- --nocapture
```

The diagnostic test was removed after capturing the output; it is not part of any gate.

## Identity checks (proves the snapshots are the right states)

| source | frame | `state_hash` |
| --- | --- | --- |
| client load-back | 51 | `62eedcc783142bd0` |
| host load-back (adopted at resync) | 90 | `53f671c6598c54e4` |

These are byte-for-byte the hashes named by the peer log:
`DESYNC frame=75 local=62eedcc783142bd0 host=e2a3aea7df946cfa` and
`adopting host's engine snapshot frame=90 ... adopted_hash="53f671c6598c54e4"`.
The client's frame-75 local hash equals its frame-51 snapshot hash, so the client's
hashed state had been frozen since the terminal boundary.

## Top-level `EngineInner` field diff (client@51 vs host@90)

| field | client@51 | host@90 | same? |
| --- | --- | --- | --- |
| `mission_domain` | `77b065dc1f5a14a6` | `942f2cc46401aaf8` | **NO** |
| `control` | `044dc7a39b034fa6` | `044dc7a39b034fa6` | yes |
| `ai` | `61f25ac3da98d8c2` | `61f25ac3da98d8c2` | yes |
| `world` | `3a033ee77c365ef8` | `3a033ee77c365ef8` | yes |
| `script_domains` | `d934d6623179e0a1` | `d934d6623179e0a1` | yes |
| `orders` | `a2153a5a272c340b` | `a2153a5a272c340b` | yes |
| `scripts` | `474994c60ab802a3` | `474994c60ab802a3` | yes |
| `players` | `67bf932ab8b3f205` | `61621aae3a553e4d` | **NO** |
| `feedback` | `f94c05f3e85bf393` | `f94c05f3e85bf393` | yes |

`control` (frame counter and mission clock) is **identical** — this disproves the
round-1 clock hypothesis. `orders` (sequence ids) is **identical** — this disproves
the round-2 sequence-ID hypothesis.

## Subfield diff

| field | client@51 | host@90 | same? |
| --- | --- | --- | --- |
| `mission_domain.state` | `bf22d1e3c85410f6` | `bf22d1e3c85410f6` | yes |
| `mission_domain.mission_stat` | `fc7791df4a95c578` | `fc7791df4a95c578` | yes |
| `mission_domain.achievements` | `08fb581341eef3b9` | `f5f50b6565344581` | **NO** |
| `mission_domain.campaign` | `c2d0312c60acc166` | `119fe269cffa39dd` | **NO** |
| `mission_domain.diplomacy` | `28af1ead828da21f` | `28af1ead828da21f` | yes |
| `mission_domain.short_briefings` | `2574196c223bcc43` | `2574196c223bcc43` | yes |
| `players.seats` | `a83a0323723bd951` | `48a40bc268980c6d` | **NO** |
| `players.macro_store` | `c77b3abb6f87acd9` | `c77b3abb6f87acd9` | yes |
| `players.auto_queues` | `c77b3abb6f87acd9` | `c77b3abb6f87acd9` | yes |
| `players.tactical` | `ea0e41f47d65fc31` | `ea0e41f47d65fc31` | yes |
| `players.fog_of_war` | `3dfa3476a6e173c4` | `3dfa3476a6e173c4` | yes |

## Exact differing leaves (JSON diff of the serialized fields)

```
seats[1].connected:                                   true -> false
campaign.missions[21].attempt_history.attempts[0]
  .achievement_attestation:                           null -> { ... }
achievements.history_promotion_attempted:             false -> true
```

`seats[1].connected` changes because the resync disconnects and reconnects the peer:
the host log shows `seat disconnected ... PlayerId(1)` at `02:54:26.485`, after the
frame-75 DESYNC at `02:54:26.403`, so it is a consequence rather than the cause.

The other two leaves are the operative difference. Both are written by
`EngineInner::promote_mission_achievement_results` (`engine/achievements.rs`), called from
`TerminalDebriefingContext`'s `settle_terminal_debriefing`
(`game_session/terminal_debriefing.rs`). That mutation is made **outside** a frame
transaction, so the rewind buffer's pre-tick checkpoints do not carry it. A late-input
rollback restores a checkpoint from before the promotion and the seat that rolled back
loses the attestation while the other seat keeps it; the next state-hash comparison
(frame 75) then mismatches.

## Round-3 attempted fix and its result (reverted)

`promote_terminal_achievements` was extracted and re-applied on every frame with an active
terminal debriefing (idempotent via `history_promotion_attempted`). Rust suites stayed
green (`engine` 4952 passed, `client-release` 2816 passed), release binary built from
that tree, but isolated `multiplayer_e2e.py --only H36 --jobs 1` (`/home/admin/d21-fix-round3-H36`)
still hung: the DESYNC moved from frame 75 to frame 50. Re-applying the out-of-band
mutation at a seat-dependent frame is not deterministic either. The correct fix has to
put the attestation into the deterministic command stream (or otherwise make its frame
and value authoritative on every seat) rather than re-running a host-side operation.

## Conclusion

The first divergent fields at the frame-75 comparison are
`achievements.history_promotion_attempted` and the campaign attempt's
`achievement_attestation`, both written by an out-of-band terminal-debriefing promotion
that rollback does not replay. Neither the clock, the sequence ids, nor the seat
connection flag is the cause. D21/#128 remains open.
