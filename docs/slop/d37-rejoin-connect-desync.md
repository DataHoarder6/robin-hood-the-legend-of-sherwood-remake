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

## The fix: resend at the retained original target (2026-12-13)

The obvious resend (queue `ConnectSeat` to the joining writer stamped
after the snapshot frame, mirroring the cached-`BeginSim` resend) is
not sufficient by itself: the host applied the connect at its original
target frame, so a resend stamped two frames after the snapshot can
straddle a multiple-of-25 hash boundary (host applies at 25, joiner at
27) and still desync. The shipped rule keeps every boundary converged:

- `publish_connect_seats` retains the published target frame and
  nickname on the seat (`connect_target_frame`/`connect_nickname`,
  `peer_sessions.rs`), carried across an `ActiveReplacement` reclaim
  exactly like `sim_connected`.
- In `prepare_peer_session`'s opening queue, a `sim_connected` seat
  whose snapshot frame predates the retained target receives the
  `ConnectSeat` again, joiner-only, stamped at the retained original
  target with the retained nickname. A snapshot at or past the target
  already carries the connect, so nothing is resent. The host's own
  engine and every other writer receive no second connect.
- The joiner queues it as a late input; the rollback splice replays
  it into the adopted journal at its original slot, so the pre-tick
  state at every later multiple-of-25 boundary (hashes are sampled
  pre-tick) already includes the connect the host hashed. A fresh
  snapshot-relative stamp would instead apply after a boundary the
  host already crossed, reintroducing this desync there. The retained
  nickname matters for the same reason: `ConnectSeat` overwrites the
  hashed seat nickname, so resending under the reclaim's Hello name
  would diverge whenever it differs.

Evidence on `249899d9c` (`case-H40-249899d9cf8b`): the gen-2 reclaim
lands identically (`ActiveReplacement`, snapshot frame 1), and the
gen-2 guest recording now executes `ConnectSeat` at its original
target (timeline 2) instead of never. The run records zero `DESYNC`
events, `desync_count=0` in every hash sample through frame 650, and
matches at compared frame 25 onward. H40 still fails elsewhere (see
below), so the DEFECTS row stays `open` until a full observed run.

## Regressions

- `adopted_frame1_guest_ticks_in_lockstep_with_host_through_frame_25`
  (`crates/robin_engine/src/engine/rollback_safe/tests.rs`): green.
  Proves an adopted frame-1 engine ticks identically to its host
  through frame 25 when both apply the same commands; the engine tick
  is not the fault.
- `rejoined_seat_writer_receives_its_connect_after_the_snapshot_frame`
  (`crates/robin_rs/src/multiplayer/native/server/tests.rs`): green
  (un-ignored). Drives the exact `ActiveReplacement` admission order
  and asserts the replacement writer receives `ConnectSeat` stamped
  after the adopted snapshot frame. Failed on the unfixed tree with
  the writer holding only `Welcome` + `InitialSnapshot`.
- `rejoined_connect_resend_keeps_the_straddled_hash_boundary_converged`
  (same file): green. Host applies at boundary frame 25, gen-2 adopts
  frame 24; asserts exactly one resend at the original target 25, so
  no snapshot-relative stamp (26) straddles the frame-25 hash.

Corroborating family member: proof5 (`case-H40-7dee68166838`) hangs at
the mission-22 win prompt with host frame 2 vs peer frame 3 — seat
frame drift at transitions, same admission-order family, not separately
fixed here.

2026-12-13 follow-up (`case-H40-249899d9cf8b`, snapshot
`249899d9cf8b6321f7972676b16d88c30845d505`): H40 verdict `failed`, but
not on this mechanism. The D37 reconvergence above holds (zero desyncs
through six completed missions); the run dies at mission 22 when the
peer, after a transport disconnect/reconnect, adopts snapshot frame 19
and then receives `BeginSim{20}`, which the client admission machine
rejects (`PeerWaitingForBegin{19}` requires frame == snapshot frame,
`runtime/admission.rs`), ending the peer session. That is the cached-
`BeginSim` precedent's own off-by-one on a reconnect whose snapshot
advanced past the barrier frame — the proof5 frame-drift family, not
covered by this fix. The D37 mechanism is closed by the recording and
hash evidence; the H40 row needs that BeginSim/snapshot ordering fixed
before it can go `observed`.
