# D37 — rejoined seat misses its ConnectSeat (tick-25 desync)

Evidence: `case-H40-f89d7b012044` (base `f89d7b012`), mission 21
(`H01_Lin_VL`), H40 rejoin fault at mission_index 2. Peer log records
`DESYNC frame=25 local=da8f5075ca1554ed host=8ea8b87bb8300b09
last_rollback_path=none pending_input_frames=3`. Host log records the
replacement claim: `kind=ActiveReplacement generation=2` at
07:49:36.635, then `sending initial snapshot frame=1`.

## Divergence point

The two seats' recordings for mission 21 (`installs/{host,peer1}` first
missions) diverge in exactly one command:

- Host applies `ConnectSeat{player_id:1}` on its timeline frame 2 tick
  (host recording `tb=2`), after `MinimapResize` and
  `PerformOrientation` in the same batch.
- The rejoined guest never executes `ConnectSeat` in this generation
  (guest recording: frames 2 and 9 carry no commands; the first
  `ConnectSeat` executes at `tb=36` after the desync resync). Every
  other hourglass command agrees frame-for-frame from `tb=3` on.

The guest engine therefore keeps `players.seat[1].connected=false`
while the host's is `true`, so the full `EngineInner::state_hash`
first differs at the frame-25 comparison boundary. No rollback is
involved (`last_rollback_path=none`): the command was never delivered,
not dropped late.

## Mechanism

1. Host admits the first guest incarnation at frame cursor 0.
   `publish_connect_seats` broadcasts
   `ConnectSeat{target=cursor+2=2}` to the writers registered then
   (`crates/robin_rs/src/multiplayer/native/server.rs:1138`).
2. The harness kills the guest process. Before the host reader releases
   the seat, the relaunched guest claims the same seat as an
   `ActiveReplacement`. `claim_seat` preserves `sim_connected=true`
   across the active reclaim
   (`crates/robin_rs/src/multiplayer/native/peer_sessions.rs:462`).
3. `admit_provisional_sessions` skips `sim_connected` seats, so
   `publish_connect_seats` never re-runs for the replacement writer.
   The opening path (`prepare_peer_session`) replays `Welcome`,
   `InitialSnapshot` (frame 1, taken before the host's frame-2 tick
   applied the connect) and the cached `BeginSim` — but no
   `ConnectSeat`.

A `Reconnect` reclaim (seat released first) does re-publish and
converges; only the `ActiveReplacement` order loses the command. The
gen-2 resync in the same evidence (`tb=36`) applies `ConnectSeat` on
both seats and hashes agree again, which is why later missions in the
run mostly converged despite repeated rejoins.

## Why no fix lands with this investigation

The obvious resend (queue `ConnectSeat` to the joining writer stamped
after the snapshot frame, mirroring the cached-`BeginSim` resend) is
not sufficient by itself: the host applied the connect at its original
target frame, so a resend stamped two frames after the snapshot can
straddle a multiple-of-25 hash boundary (host applies at 25, joiner at
27) and still desync. Choosing the stamp/all-seats rule that keeps
every boundary converged is a protocol decision, and proving it needs
the H40 process row green. Until then the transport regression stays
red by design.

## Regressions

- `adopted_frame1_guest_ticks_in_lockstep_with_host_through_frame_25`
  (`crates/robin_engine/src/engine/rollback_safe/tests.rs`): green.
  Proves an adopted frame-1 engine ticks identically to its host
  through frame 25 when both apply the same commands; the engine tick
  is not the fault.
- `rejoined_seat_writer_receives_its_connect_after_the_snapshot_frame`
  (`crates/robin_rs/src/multiplayer/native/server/tests.rs`): red by
  design (`#[ignore]` naming D37). Drives the exact
  `ActiveReplacement` admission order and asserts the replacement
  writer receives `ConnectSeat` stamped after the adopted snapshot
  frame. Fails on the unfixed tree with the writer holding only
  `Welcome` + `InitialSnapshot`.

Corroborating family member: proof5 (`case-H40-7dee68166838`) hangs at
the mission-22 win prompt with host frame 2 vs peer frame 3 — seat
frame drift at transitions, same admission-order family, not separately
fixed here.
