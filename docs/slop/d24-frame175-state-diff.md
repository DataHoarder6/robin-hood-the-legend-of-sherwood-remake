# D24: per-field state diff at the first mission-2 desync (frame 175)

This is the direct state investigation required before any D24 fix is proposed. It
follows the D21 round-3 method (`docs/slop/d21-frame75-state-diff.md`): decode the
native `Engine` snapshots embedded in the client replay and hash every top-level
and selected subfield with `robin_util::state_hash::compute`.

Evidence root: `minipc:/home/admin/h36-final-tree-e2e/H36/1/` (snapshot
`deffef1d5a24f5d789007066b97e48416a864a66`, binary sha256
`8347f43f9c989bc63d194b2aadb8c0bc8274d191b7e1910d7778eb41e8b31d0b`).

## How the states were obtained

The client replay
(`installs/peer1/replays/2026-11-29T10-22-06+02-00-563.mission/00000000.rhrec.jsonl`)
embeds `lb.snapshot` records whose `payload` is a byte-array bitcode `Engine`
snapshot. A temporary diagnostic in
`crates/robin_engine/src/engine/rollback_safe/tests.rs` decoded them with
`Engine::decode_native_snapshot`; it was removed after the capture and is not a
gate test.

Two snapshots bracket the first desync:

| source | replay `f` | `snapshot.timeline_frame` | `state_hash` |
| --- | --- | --- | --- |
| client load-back (local state at the desync) | 190 | 175 | `c6dcf7d9579ff141` |
| client adoption of the host snapshot after resync | 192 | 189 | `dd63e159807d386d` |

These are byte-for-byte the hashes in `logs/peer1.log`: the first DESYNC line is
`frame=175 local=c6dcf7d9579ff141 host=c16db1cd58ee8ae1`, and adoption is logged
as `adopting host's engine snapshot frame=189 ... adopted_hash="dd63e159807d386d"`.
The payload length of the second snapshot (313556) equals the adoption log's
`bytes=313556`. The right states were decoded.

The host replay carries **no** `lb` records at all, so the host's full state at
frame 175 is not recoverable from this evidence. The comparison below is
therefore client@175 against the host state adopted at 189 — a 14-frame gap —
and only frame-invariant differences can be read as causal.

## Top-level hash diff (client@175 vs host@189)

| field | client@175 | host@189 | same? |
| --- | --- | --- | --- |
| `mission_domain` | `4f5f5cfe27e1e488` | `be785ff345ed127e` | no |
| `control` | `9287e22f45868b68` | `775c2a86c8b674d1` | no |
| `ai` | `254377dfb530a0ab` | `784119948e1c9180` | no |
| `world` | `ce9ee99d2eae52ef` | `300dc845b4ccc8da` | no |
| `script_domains` | `196b813f30ecab29` | `196b813f30ecab29` | yes |
| `orders` | `5ce3b232f78ca9ef` | `bb57885b002ca44e` | no |
| `scripts` | `0d7631b307afbc81` | `0d7631b307afbc81` | yes |
| `players` | `17be48405380d3d6` | `37f57abc99caf35f` | no |
| `feedback` | `88f3266388903a3d` | `53e042a521822689` | no |

Subfields that *did not* change across the gap:
`mission_domain.cheat_used_flags`, `short_briefings`, `mission_stat`, `dead_pc`,
`diplomacy`, **and `mission_domain.campaign`** (`e427f5bfdb613115` on both);
`players.macro_store`, `auto_queues`, `tactical`, `fog_of_war`;
`feedback.ground_mark`, `cutscene_camera`, `pending_side_effects`.

## Focused leaf diff

Four subtrees were diffed leaf by leaf:

- `mission_domain.achievements`: **one** difference — `metrics.duration_frames`
  `175 -> 189`. No `history_promotion_attempted`, no attestation leaf. Unlike
  D21, the out-of-band achievement/campaign mutation is **not** present here.
- `mission_domain.campaign`: **zero** differences.
- `players.seats`: **one** difference — `seats[1].connected` `true -> false`,
  the resync's own disconnect/reconnect, therefore a consequence.
- `orders.sequence_manager.actor_live`: 18 differences, all sequence IDs and
  live-actor entries (for example `Soldier:104` present only on the client,
  `Soldier:179` present only on the host, and many IDs differing by 1–237).

The broad diff also shows the expected 14-frame clock advancement
(`control.frame_counter` 175→189, `active_elapsed_ticks` 175→189, RNG, sound
timers, titbit phases) and the order/sequence churn that follows it.

## Input evidence at the rollback

Both replays record the same commands on frames 172–177: one
`PerformOrientation { mouse_map: { x: 673, y: 2162 } }` for each of player 0 and
player 1, with `run_hourglass=true`, `simulation_body_allowed=true`. The DESYNC
line reports `last_rollback_earliest=174 last_rollback_target=175
last_rollback_replayed=1`: a single frame was rewound and replayed with a late
input. This is the same shape as the `PerformOrientation` late-input hypothesis
investigated in D21 rounds 1–2, where sequence anchoring was attempted and did
not change the process-level outcome.

## Conclusion

No new out-of-band mutation was found at the first D24 desync: campaign and
achievement state are identical across the available snapshots, and the only
seat-state difference is the resync's connection flag. The remaining divergence
is in sequence/order allocation around a one-frame late `PerformOrientation`
rollback, consistent with an already-investigated and unresolved mechanism.

The host's state at frame 175 is absent from the evidence, so a same-frame
per-field diff is not possible in this wave. No authoritative-command fix can
be justified from a 14-frame-gap comparison, and a speculative sequence patch
would repeat D21 round 2's failed attempt. **D24 stays open.** No hash cadence,
desync count or assertion was weakened; the named failing regression the row
requires still has to be written before any fix is proposed.
