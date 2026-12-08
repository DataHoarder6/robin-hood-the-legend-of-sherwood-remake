---- MODULE RollbackTimeline ----
\* A small model of the mission-owned timeline: the per-frame command
\* journal, the pre-tick checkpoints and rewind-session cache derived from
\* it, and late-input splicing.
\*
\* Code this models (robin-hood-remake, fork/main at the sync commit named in
\* the generated skill):
\*   crates/robin_rs/src/rewind.rs
\*     RewindBuffer::{begin_frame, end_frame_input, splice_late_input,
\*                     rewind_to_observe_inner, publish_reconstructed_frames}
\*   crates/robin_engine/src/sim_timeline.rs
\*     TimelineHistory::{commit_frame_input, append_input, replace_frame_inputs}
\*     SnapshotHistory::{remember, restore, truncate_after}
\*
\* Abstraction: a simulated engine state is the command sequence applied to
\* it, because the simulation is deterministic (the repo's premise; the
\* rollback checker compares state hashes). A checkpoint or cache entry is a
\* pair (frame, sequence captured at that frame), and a rewind replays journal
\* frames forward from the best pair at or before the target.
\*
\* Out of scope, by construction: paused transactions, snapshot adoption and
\* reconnect, command ordering within a frame, and Engine fields that are not
\* a function of admitted commands. Each has its own invariant elsewhere.

EXTENDS Naturals, Sequences, FiniteSets, TLC

CONSTANTS Frames,        \* frames 0 .. Frames-1 exist
  MaxPerFrame,           \* bound on commands spliced into one frame
  CacheCapacity          \* RewindBuffer's SESSION_CACHE_FRAMES

Commands == {"c1", "c2"}

VARIABLES journal, live, liveFrame, dirty, checkpoints, cache

vars == <<journal, live, liveFrame, dirty, checkpoints, cache>>

EmptyJournal == [f \in 0 .. Frames - 1 |-> <<>>]

\* The state reached by replaying the first t journal frames from the anchor.
RECURSIVE RangeConcat(_, _, _)
RangeConcat(j, i, t) ==
  IF i = t THEN <<>> ELSE j[i] \o RangeConcat(j, i + 1, t)

Canonical(t) == RangeConcat(journal, 0, t)

\* Replay from a retained (frame, state) pair up to frame t.
ReplayFrom(r, t) == r.seq \o RangeConcat(journal, r.frame, t)

\* Keep the n highest-frame records, one per frame (the code's BTreeMap
\* pop_first loop).
KeepHighest(S, n) ==
  LET frames == {r.frame: r \in S}
    cut == Cardinality(frames) - n
  IN IF cut <= 0
     THEN S
     ELSE {r \in S: Cardinality({g \in frames: g <= r.frame}) > cut}

\* The replay start the code selects: a checkpoint at or before t must exist
\* (SnapshotHistory::restore), and the cache is used only when it is strictly
\* newer than that checkpoint (rewind_to_observe_inner).
BestStart(t) ==
  LET cps == {r \in checkpoints: r.frame <= t}
    cp == CHOOSE r \in cps: \A o \in cps: o.frame <= r.frame
    cs == {r \in cache: r.frame <= t}
    ca == CHOOSE r \in cs: \A o \in cs: o.frame <= r.frame
  IN IF cs /= { } /\ ca.frame > cp.frame THEN ca ELSE cp

TypeOK ==
  /\ journal \in [0 .. Frames - 1 -> Seq(Commands)]
  /\ live \in Seq(Commands)
  /\ liveFrame \in 0 .. Frames
  /\ dirty \in BOOLEAN
  /\ \A r \in checkpoints \cup cache:
       /\ r.frame \in 0 .. Frames
       /\ r.seq \in Seq(Commands)

\* Every retained derived state is exactly the journal replay of its frame.
\* SnapshotHistory::restore and the session cache are sound only under this.
DerivedCanonical ==
  \A r \in checkpoints \cup cache: r.seq = Canonical(r.frame)

\* While no late input is outstanding, the live engine is the journal replay.
LiveCanonical ==
  ~dirty => live = Canonical(liveFrame)

Init ==
  /\ journal = EmptyJournal
  /\ live = <<>>
  /\ liveFrame = 0
  /\ dirty = FALSE
  /\ checkpoints = {[frame |-> 0, seq |-> <<>>]}
  /\ cache = { }

\* One simulated frame: begin_frame captures the pre-tick state, the tick
\* applies the frame's commands, commit publishes both. The dense tier keeps
\* every frame (RewindBuffer.recent_checkpoints, CheckpointPolicy::EveryFrame).
Tick ==
  /\ liveFrame < Frames
  /\ ~dirty
  /\ checkpoints' = checkpoints \cup {[frame |-> liveFrame, seq |-> live]}
  /\ live' = live \o journal[liveFrame]
  /\ liveFrame' = liveFrame + 1
  /\ UNCHANGED <<journal, dirty, cache>>

\* RewindBuffer.splice_late_input(f, input): journal the input at f, then drop
\* every derived state newer than f (recent checkpoints, pending capture,
\* session cache). The checkpoint at f is the pre-tick state and stays valid.
\* A splice below the live frame leaves the live engine stale until a rewind.
Splice(f, c) ==
  /\ f < liveFrame
  /\ Len(journal[f]) < MaxPerFrame
  /\ journal' = [journal EXCEPT ![f] = Append(@, c)]
  /\ checkpoints' = {r \in checkpoints: r.frame <= f}
  /\ cache' = { }
  /\ dirty' = TRUE
  /\ UNCHANGED <<live, liveFrame>>

\* rewind_to_observe_inner / rewind_from_recent_timeline_history: reconstruct t
\* from the best start, then republish corrected checkpoints and cache entries.
\* Corrected transactions are published only after the whole replay succeeds.
Intermediates(t) ==
  LET s == BestStart(t)
  IN {[frame |-> i, seq |-> ReplayFrom(s, i)]: i \in s.frame .. t}

Rewind(t) ==
  /\ t <= liveFrame
  /\ {r \in checkpoints: r.frame <= t} /= { }
  /\ live' = ReplayFrom(BestStart(t), t)
  /\ liveFrame' = t
  /\ dirty' = FALSE
  /\ checkpoints' = {r \in checkpoints: r.frame < BestStart(t).frame} \cup Intermediates(t)
  /\ cache' = KeepHighest((cache \ {r \in cache: r.frame > t}) \cup Intermediates(t), CacheCapacity)
  /\ UNCHANGED journal

Next ==
  Tick
  \/ (\E f \in 0 .. Frames - 1, c \in Commands: Splice(f, c))
  \/ (\E t \in 0 .. Frames: Rewind(t))

Spec == Init /\ [][Next]_vars

====
