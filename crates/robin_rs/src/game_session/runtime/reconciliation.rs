//! Network inputs and hash samples belonging to one prediction generation.

use super::TimelineFrame;
use robin_engine::player_command::PlayerInput;
use serde::Serialize;
use std::collections::BTreeMap;

/// Maximum retained hash samples per map, local or peer. A flood of
/// far-future peer hashes can never grow past this.
const MAX_HASH_SAMPLES: usize = 256;
/// How far beyond the newest locally observed frame a peer-supplied input
/// target or hash frame may lie before it is dropped at admission. Mirrors
/// the server's stamped-target window.
const MAX_PREDICTION_WINDOW_FRAMES: u32 = 250;
/// Maximum distinct future frames with queued inputs.
const MAX_PENDING_INPUT_FRAMES: usize = 256;

#[derive(Default, Serialize)]
pub(in crate::game_session) struct NetworkReconciliation {
    pending_inputs: BTreeMap<TimelineFrame, Vec<PlayerInput>>,
    peer_hashes: BTreeMap<u32, u64>,
    local_hashes: BTreeMap<u32, u64>,
    /// Newest frame the local timeline has observed (tick, adoption or
    /// hash comparison). Peer-supplied frames beyond this plus
    /// [`MAX_PREDICTION_WINDOW_FRAMES`] are dropped at admission; `None`
    /// until the timeline first steps, when nothing can be judged yet.
    reference_frame: Option<u32>,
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
    fn note_reference(&mut self, frame: u32) {
        self.reference_frame = Some(self.reference_frame.map_or(frame, |r| r.max(frame)));
    }

    /// Admission bound for a peer-supplied frame: the newest locally
    /// observed frame plus the prediction window, when one is known.
    fn prediction_ceiling(&self) -> Option<u32> {
        let newest_local = self.local_hashes.keys().next_back().copied();
        let reference = match (self.reference_frame, newest_local) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, None) => a,
            (None, b) => b,
        };
        reference.map(|frame| frame.saturating_add(MAX_PREDICTION_WINDOW_FRAMES))
    }

    pub(in crate::game_session) fn queue_input(
        &mut self,
        frame: TimelineFrame,
        input: PlayerInput,
    ) {
        // Client admission: BroadcastInput decode enforces only the
        // absolute MAX_PLAYERS window (it has no coop context); the seat
        // must also lie inside the engine's player window here.
        if usize::from(input.player_id.0) >= robin_engine::coop::MAX_PLAYERS {
            tracing::warn!(
                player = input.player_id.0,
                frame = frame.number(),
                "multiplayer: dropping input from a seat outside the player window"
            );
            return;
        }
        if let Some(ceiling) = self.prediction_ceiling()
            && frame.number() > ceiling
        {
            tracing::warn!(
                frame = frame.number(),
                ceiling,
                "multiplayer: dropping far-future input target beyond the prediction window"
            );
            return;
        }
        if !self.pending_inputs.contains_key(&frame)
            && self.pending_inputs.len() >= MAX_PENDING_INPUT_FRAMES
        {
            tracing::warn!(
                frame = frame.number(),
                "multiplayer: dropping input; pending future frames are capped"
            );
            return;
        }
        self.pending_inputs.entry(frame).or_default().push(input);
    }

    pub(in crate::game_session) fn take_inputs(
        &mut self,
        frame: TimelineFrame,
    ) -> Vec<PlayerInput> {
        self.note_reference(frame.number());
        self.pending_inputs.remove(&frame).unwrap_or_default()
    }

    pub(in crate::game_session) fn pending_frame_count(&self) -> usize {
        self.pending_inputs.len()
    }

    pub(in crate::game_session) fn discard_inputs_before(&mut self, frame: TimelineFrame) {
        self.pending_inputs.retain(|&queued, _| queued >= frame);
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
        self.note_reference(frame.number());
        if replacement {
            self.abandon_prediction();
        } else {
            self.discard_inputs_before(frame);
            self.peer_hashes.retain(|&f, _| f >= frame.number());
            self.local_hashes.clear();
        }
    }

    pub(in crate::game_session) fn admit_remote_hash(&mut self, frame: u32, hash: u64) {
        if let Some(ceiling) = self.prediction_ceiling()
            && frame > ceiling
        {
            tracing::warn!(
                frame,
                ceiling,
                "multiplayer: dropping far-future peer hash beyond the prediction window"
            );
            return;
        }
        self.peer_hashes.insert(frame, hash);
        while self.peer_hashes.len() > MAX_HASH_SAMPLES {
            self.peer_hashes.pop_first();
        }
    }

    pub(in crate::game_session) fn remember_local_hash(&mut self, frame: u32, hash: u64) {
        self.note_reference(frame);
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
        self.note_reference(current.number());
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
    use robin_engine::player_command::PlayerCommand;

    #[test]
    fn diagnostic_serialization_cannot_restore_prediction_authority() {
        let json = serde_json::to_value(NetworkReconciliation::default()).unwrap();
        assert!(serde_json::from_value::<NetworkReconciliation>(json).is_err());
    }

    #[test]
    fn initial_adoption_retains_future_wire_events_but_replacement_discards_generation() {
        let mut network = NetworkReconciliation::default();
        for frame in [3, 7] {
            network.queue_input(
                TimelineFrame::from_wire(frame),
                PlayerCommand::QuitMissionRequested.into(),
            );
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
    fn far_future_origin_target_and_hash_frames_are_bounded() {
        let mut network = NetworkReconciliation::default();
        // Establish the current frame (10) as the prediction reference.
        assert!(network.take_inputs(TimelineFrame::from_wire(10)).is_empty());
        // A far-future target must be dropped, not queued indefinitely.
        network.queue_input(
            TimelineFrame::from_wire(10_000),
            PlayerCommand::QuitMissionRequested.into(),
        );
        assert_eq!(network.pending_frame_count(), 0);
        // An out-of-window player id must be dropped at admission.
        network.queue_input(
            TimelineFrame::from_wire(11),
            robin_engine::player_command::PlayerInput::new(
                robin_engine::player_command::PlayerId(99),
                PlayerCommand::QuitMissionRequested,
            ),
        );
        assert_eq!(network.pending_frame_count(), 0);
        // A far-future peer hash must be dropped, not retained forever.
        network.remember_local_hash(10, 1);
        network.admit_remote_hash(u32::MAX, 9);
        assert!(
            network
                .take_due_comparisons(TimelineFrame::from_wire(u32::MAX))
                .is_empty(),
            "far-future peer hash was retained"
        );
    }

    #[test]
    fn peer_hashes_flood_stays_at_cap() {
        let mut network = NetworkReconciliation::default();
        for frame in 0..1_000 {
            network.admit_remote_hash(frame, u64::from(frame));
        }
        let retained = network
            .take_due_comparisons(TimelineFrame::from_wire(u32::MAX))
            .len();
        assert!(
            retained <= 256,
            "peer_hashes flood retained {retained} entries, cap is 256"
        );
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
}
