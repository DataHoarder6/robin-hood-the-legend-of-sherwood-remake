//! Network inputs and hash samples belonging to one prediction generation.

use super::TimelineFrame;
use robin_engine::player_command::{PlayerId, PlayerInput};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Distinct future frames one seat may hold in `pending_inputs`.
pub(in crate::game_session) const MAX_PENDING_INPUT_FRAMES_PER_SEAT: usize = 128;
/// Queued commands one seat may hold across every frame.
pub(in crate::game_session) const MAX_PENDING_INPUTS_PER_SEAT: usize = 512;
/// Hash samples kept per side. Older samples are either compared already or
/// obsolete; a peer cannot grow this map by naming far-future frames.
const MAX_HASH_SAMPLES: usize = 256;

/// One seat's future inputs, with its entry count kept in step with the map.
#[derive(Default, Serialize)]
#[serde(transparent)]
struct SeatPendingInputs {
    frames: BTreeMap<TimelineFrame, Vec<PlayerInput>>,
    #[serde(skip)]
    entries: usize,
}

impl SeatPendingInputs {
    fn queue(
        &mut self,
        seat: PlayerId,
        frame: TimelineFrame,
        input: PlayerInput,
    ) -> Result<(), PendingInputRejection> {
        // The frame cap is checked first so a full seat always reports the
        // structural limit for a new key.
        if !self.frames.contains_key(&frame)
            && self.frames.len() >= MAX_PENDING_INPUT_FRAMES_PER_SEAT
        {
            return Err(PendingInputRejection::Frames {
                seat,
                queued: self.frames.len(),
                limit: MAX_PENDING_INPUT_FRAMES_PER_SEAT,
            });
        }
        if self.entries >= MAX_PENDING_INPUTS_PER_SEAT {
            return Err(PendingInputRejection::Entries {
                seat,
                queued: self.entries,
                limit: MAX_PENDING_INPUTS_PER_SEAT,
            });
        }
        self.frames.entry(frame).or_default().push(input);
        self.entries += 1;
        Ok(())
    }

    fn take(&mut self, frame: TimelineFrame) -> Vec<PlayerInput> {
        let taken = self.frames.remove(&frame).unwrap_or_default();
        self.entries -= taken.len();
        taken
    }

    fn discard_before(&mut self, frame: TimelineFrame) {
        let removed: usize = self
            .frames
            .range(..frame)
            .map(|(_, inputs)| inputs.len())
            .sum();
        self.frames.retain(|&queued, _| queued >= frame);
        self.entries -= removed;
    }

    fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

/// Why the pending-input bounds refused one seat's input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(in crate::game_session) enum PendingInputRejection {
    #[error("seat {seat:?} already holds {queued} pending input frames (limit {limit})")]
    Frames {
        seat: PlayerId,
        queued: usize,
        limit: usize,
    },
    #[error(
        "seat {seat:?} already holds {queued} pending inputs across all frames (limit {limit})"
    )]
    Entries {
        seat: PlayerId,
        queued: usize,
        limit: usize,
    },
}

#[derive(Default, Serialize)]
pub(in crate::game_session) struct NetworkReconciliation {
    pending_inputs: BTreeMap<PlayerId, SeatPendingInputs>,
    peer_hashes: BTreeMap<u32, u64>,
    local_hashes: BTreeMap<u32, u64>,
    /// Diagnostics: the most recent frame whose hashes were compared, match or
    /// mismatch. Survives prediction recovery because the comparison happened;
    /// only a new `BeginSim` generation clears it (its frame belongs to the
    /// generation that was abandoned, not the one starting now).
    last_compared_hash_frame: Option<u32>,
    /// Diagnostics: mismatches observed in this mission. A recovery reconnects
    /// but does not erase what the peer already observed.
    desync_count: u64,
}

impl NetworkReconciliation {
    pub(in crate::game_session) fn queue_input(
        &mut self,
        frame: TimelineFrame,
        input: PlayerInput,
    ) -> Result<(), PendingInputRejection> {
        let seat = input.player_id;
        self.pending_inputs
            .entry(seat)
            .or_default()
            .queue(seat, frame, input)
    }

    pub(in crate::game_session) fn take_inputs(
        &mut self,
        frame: TimelineFrame,
    ) -> Vec<PlayerInput> {
        let mut taken = Vec::new();
        self.pending_inputs.retain(|_, seat_inputs| {
            taken.extend(seat_inputs.take(frame));
            !seat_inputs.is_empty()
        });
        taken
    }

    pub(in crate::game_session) fn pending_frame_count(&self) -> usize {
        let mut frames = BTreeSet::new();
        for seat_inputs in self.pending_inputs.values() {
            frames.extend(seat_inputs.frames.keys().copied());
        }
        frames.len()
    }

    #[cfg(test)]
    pub(in crate::game_session) fn pending_entry_count(&self) -> usize {
        self.pending_inputs
            .values()
            .map(|seat_inputs| seat_inputs.entries)
            .sum()
    }

    pub(in crate::game_session) fn discard_seat_inputs(&mut self, seat: PlayerId) {
        self.pending_inputs.remove(&seat);
    }

    pub(in crate::game_session) fn discard_inputs_before(&mut self, frame: TimelineFrame) {
        self.pending_inputs.retain(|_, seat_inputs| {
            seat_inputs.discard_before(frame);
            !seat_inputs.is_empty()
        });
    }

    pub(in crate::game_session) fn discard_pending_inputs(&mut self) {
        self.pending_inputs.clear();
    }

    /// Reconnect/resynchronization abandons every sample derived from the old state.
    pub(in crate::game_session) fn abandon_prediction(&mut self) {
        self.pending_inputs.clear();
        self.peer_hashes.clear();
        self.local_hashes.clear();
    }

    /// Initial snapshot adoption preserves already received future wire events;
    /// replacement snapshots discard the abandoned stream completely.
    pub(in crate::game_session) fn adopt_snapshot(
        &mut self,
        frame: TimelineFrame,
        replacement: bool,
    ) {
        if replacement {
            self.abandon_prediction();
        } else {
            self.discard_inputs_before(frame);
            self.peer_hashes.retain(|&f, _| f >= frame.number());
            self.local_hashes.clear();
        }
    }

    pub(in crate::game_session) fn admit_remote_hash(&mut self, frame: u32, hash: u64) {
        self.peer_hashes.insert(frame, hash);
        // Evict the largest frame: due comparisons (the smallest) are what the
        // host still owes, and a flood cannot displace them.
        while self.peer_hashes.len() > MAX_HASH_SAMPLES {
            self.peer_hashes.pop_last();
        }
    }

    pub(in crate::game_session) fn remember_local_hash(&mut self, frame: u32, hash: u64) {
        // Preserve the first pre-tick sample across repeated paused presentations.
        self.local_hashes.entry(frame).or_insert(hash);
        while self.local_hashes.len() > MAX_HASH_SAMPLES {
            self.local_hashes.pop_first();
        }
    }

    pub(in crate::game_session) fn has_local_hash(&self, frame: u32) -> bool {
        self.local_hashes.contains_key(&frame)
    }

    pub(in crate::game_session) fn invalidate_after(&mut self, frame: u32) {
        // Input F changes post-F state; the pre-F sample remains authoritative.
        self.local_hashes.retain(|&f, _| f <= frame);
    }

    pub(in crate::game_session) fn clear_local_hashes(&mut self) {
        self.local_hashes.clear();
    }

    pub(super) fn clear_hashes(&mut self) {
        self.local_hashes.clear();
        self.peer_hashes.clear();
    }

    pub(in crate::game_session) fn take_due_comparisons(
        &mut self,
        current: TimelineFrame,
    ) -> Vec<(u32, u64, Option<u64>)> {
        let mut comparisons = Vec::new();
        while self
            .peer_hashes
            .first_key_value()
            .is_some_and(|(&frame, _)| frame <= current.number())
        {
            let (frame, remote) = self.peer_hashes.pop_first().expect("due hash exists");
            self.last_compared_hash_frame = Some(frame);
            comparisons.push((frame, remote, self.local_hashes.get(&frame).copied()));
        }
        comparisons
    }

    /// A new `BeginSim` generation starts: forget the previous generation's
    /// compared-frame diagnostic. Called only at that boundary — prediction
    /// recovery keeps the sample because the comparison really happened, and
    /// `desync_count` stays cumulative for the whole mission.
    pub(in crate::game_session) fn reset_for_new_generation(&mut self) {
        self.last_compared_hash_frame = None;
    }

    pub(in crate::game_session) fn last_compared_hash_frame(&self) -> Option<u32> {
        self.last_compared_hash_frame
    }

    pub(in crate::game_session) fn desync_count(&self) -> u64 {
        self.desync_count
    }

    /// The peer observed a host/local mismatch at `frame`. Diagnostics only:
    /// recovery is driven by the caller, never by this counter.
    pub(in crate::game_session) fn record_desync(&mut self) {
        self.desync_count = self.desync_count.saturating_add(1);
    }
}

robin_util::deny_deserialize!(
    NetworkReconciliation,
    "network reconciliation is live prediction authority, not a saved game"
);

#[cfg(test)]
mod tests {
    use super::*;
    use robin_engine::player_command::{PlayerCommand, PlayerId};

    #[test]
    fn diagnostic_serialization_cannot_restore_prediction_authority() {
        let mut network = NetworkReconciliation::default();
        network
            .queue_input(
                TimelineFrame::from_wire(36),
                PlayerInput::new(PlayerId(2), PlayerCommand::CrouchDown),
            )
            .unwrap();
        let json = serde_json::to_value(network).unwrap();
        assert!(serde_json::from_value::<NetworkReconciliation>(json).is_err());
    }

    #[test]
    fn pending_inputs_are_capped_per_seat_by_frames() {
        let mut network = NetworkReconciliation::default();
        let seat = PlayerId(2);
        for frame in 0..MAX_PENDING_INPUT_FRAMES_PER_SEAT as u32 {
            network
                .queue_input(
                    TimelineFrame::from_wire(frame),
                    PlayerInput::new(seat, PlayerCommand::Noop),
                )
                .unwrap();
        }
        let rejected = MAX_PENDING_INPUT_FRAMES_PER_SEAT as u32;
        assert_eq!(
            network.queue_input(
                TimelineFrame::from_wire(rejected),
                PlayerInput::new(seat, PlayerCommand::Noop),
            ),
            Err(PendingInputRejection::Frames {
                seat,
                queued: MAX_PENDING_INPUT_FRAMES_PER_SEAT,
                limit: MAX_PENDING_INPUT_FRAMES_PER_SEAT,
            })
        );
        // The budget is per seat: another seat may queue the same frame.
        network
            .queue_input(
                TimelineFrame::from_wire(rejected),
                PlayerInput::new(PlayerId(3), PlayerCommand::Noop),
            )
            .unwrap();
        // Taking one of the full seat's frames frees exactly one key.
        network.take_inputs(TimelineFrame::from_wire(0));
        network
            .queue_input(
                TimelineFrame::from_wire(rejected),
                PlayerInput::new(seat, PlayerCommand::Noop),
            )
            .unwrap();
    }

    #[test]
    fn pending_inputs_are_capped_per_seat_by_entries() {
        let mut network = NetworkReconciliation::default();
        let seat = PlayerId(2);
        let frame = TimelineFrame::from_wire(5);
        for _ in 0..MAX_PENDING_INPUTS_PER_SEAT {
            network
                .queue_input(frame, PlayerInput::new(seat, PlayerCommand::Noop))
                .unwrap();
        }
        assert_eq!(
            network.queue_input(frame, PlayerInput::new(seat, PlayerCommand::Noop)),
            Err(PendingInputRejection::Entries {
                seat,
                queued: MAX_PENDING_INPUTS_PER_SEAT,
                limit: MAX_PENDING_INPUTS_PER_SEAT,
            })
        );
        assert_eq!(network.pending_entry_count(), MAX_PENDING_INPUTS_PER_SEAT);
        assert_eq!(
            network.take_inputs(frame).len(),
            MAX_PENDING_INPUTS_PER_SEAT
        );
        assert_eq!(network.pending_entry_count(), 0);
    }

    #[test]
    fn discarding_one_seat_leaves_other_seats_pending() {
        let mut network = NetworkReconciliation::default();
        for (seat, frame) in [(2, 3), (2, 4), (3, 4)] {
            network
                .queue_input(
                    TimelineFrame::from_wire(frame),
                    PlayerInput::new(PlayerId(seat), PlayerCommand::Noop),
                )
                .unwrap();
        }
        network.discard_seat_inputs(PlayerId(2));
        assert!(network.take_inputs(TimelineFrame::from_wire(3)).is_empty());
        let remaining = network.take_inputs(TimelineFrame::from_wire(4));
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].player_id, PlayerId(3));
        assert_eq!(network.pending_frame_count(), 0);
        // The discarded seat's budget is reset: it holds a full frame quota.
        for frame in 0..MAX_PENDING_INPUT_FRAMES_PER_SEAT as u32 {
            network
                .queue_input(
                    TimelineFrame::from_wire(frame),
                    PlayerInput::new(PlayerId(2), PlayerCommand::Noop),
                )
                .unwrap();
        }
    }

    #[test]
    fn pending_frame_count_counts_a_frame_shared_by_seats_once() {
        let mut network = NetworkReconciliation::default();
        for seat in [2, 3] {
            network
                .queue_input(
                    TimelineFrame::from_wire(7),
                    PlayerInput::new(PlayerId(seat), PlayerCommand::Noop),
                )
                .unwrap();
        }
        assert_eq!(network.pending_frame_count(), 1);
    }

    #[test]
    fn initial_adoption_retains_future_wire_events_but_replacement_discards_generation() {
        let mut network = NetworkReconciliation::default();
        for frame in [3, 7] {
            network
                .queue_input(
                    TimelineFrame::from_wire(frame),
                    PlayerCommand::QuitMissionRequested.into(),
                )
                .unwrap();
            network.admit_remote_hash(frame, u64::from(frame));
            network.remember_local_hash(frame, u64::from(frame));
        }
        network.adopt_snapshot(TimelineFrame::from_wire(5), false);
        assert!(network.take_inputs(TimelineFrame::from_wire(3)).is_empty());
        assert_eq!(network.pending_frame_count(), 1);
        assert_eq!(
            network.take_due_comparisons(TimelineFrame::from_wire(7)),
            vec![(7, 7, None)]
        );
        network.adopt_snapshot(TimelineFrame::from_wire(7), true);
        assert_eq!(network.pending_frame_count(), 0);
        assert!(
            network
                .take_due_comparisons(TimelineFrame::from_wire(100))
                .is_empty()
        );
    }

    #[test]
    fn comparison_diagnostics_survive_prediction_recovery() {
        let mut network = NetworkReconciliation::default();
        network.admit_remote_hash(25, 1);
        network.remember_local_hash(25, 2);
        assert_eq!(
            network.take_due_comparisons(TimelineFrame::from_wire(25)),
            vec![(25, 1, Some(2))]
        );
        assert_eq!(network.last_compared_hash_frame(), Some(25));
        network.record_desync();
        network.abandon_prediction();
        assert_eq!(network.last_compared_hash_frame(), Some(25));
        assert_eq!(network.desync_count(), 1);
    }

    #[test]
    fn last_compared_hash_frame_survives_abandon_prediction_but_clears_at_generation_start() {
        let mut network = NetworkReconciliation::default();
        network.admit_remote_hash(25, 1);
        network.remember_local_hash(25, 2);
        assert_eq!(
            network.take_due_comparisons(TimelineFrame::from_wire(25)),
            vec![(25, 1, Some(2))]
        );
        assert_eq!(network.last_compared_hash_frame(), Some(25));

        // A rollback/discarded prediction keeps the sample: that comparison
        // happened against a real state, even though the state was abandoned.
        network.abandon_prediction();
        assert_eq!(network.last_compared_hash_frame(), Some(25));

        // A new generation is the only boundary that clears it; the cumulative
        // desync counter is unaffected.
        network.record_desync();
        network.reset_for_new_generation();
        assert_eq!(network.last_compared_hash_frame(), None);
        assert_eq!(network.desync_count(), 1);
    }

    #[test]
    fn delayed_hashes_keep_exact_boundary_and_rollback_preserves_pre_input_sample() {
        let mut network = NetworkReconciliation::default();
        for frame in [25, 50] {
            network.remember_local_hash(frame, u64::from(frame));
            network.admit_remote_hash(frame, u64::from(frame));
        }
        network.remember_local_hash(25, 999);
        network.invalidate_after(25);
        assert_eq!(
            network.take_due_comparisons(TimelineFrame::from_wire(75)),
            vec![(25, 25, Some(25)), (50, 50, None)]
        );
        assert!(
            network
                .take_due_comparisons(TimelineFrame::from_wire(75))
                .is_empty()
        );
    }

    #[test]
    fn peer_hashes_are_capped_by_evicting_the_largest_frame() {
        let mut network = NetworkReconciliation::default();
        for frame in 0..MAX_HASH_SAMPLES as u32 + 32 {
            network.admit_remote_hash(frame, u64::from(frame));
        }
        // Due samples are the smallest frames, so the flood cannot displace
        // them: every retained frame is compared once the cursor passes.
        let due = network.take_due_comparisons(TimelineFrame::from_wire(u32::MAX));
        assert_eq!(due.len(), MAX_HASH_SAMPLES);
        assert_eq!(due.first().map(|sample| sample.0), Some(0));
        assert_eq!(
            due.last().map(|sample| sample.0),
            Some(MAX_HASH_SAMPLES as u32 - 1)
        );
    }
}
