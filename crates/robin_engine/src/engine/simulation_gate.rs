//! Deterministic gates which suspend part or all of simulation progress.

/// Engine-owned suspension state.
///
/// These values form one rollback aggregate because all three decide whether
/// a presented frame may advance simulation. Their declaration order matches
/// their former order on `EngineInner`; `StateHash` therefore emits exactly
/// the same byte sequence after the extraction.
///
/// Original-game behavior:
/// - The engine-lock flag gates the post-counter tick.
/// - The freeze-all flag is serialized and mutable from scripts.
/// - `FadeToBlack` uses blocking
///   presentation-only `Flip()` loops. `fade_freeze_frames_remaining` is the
///   Rust host/sim split's deterministic representation of those blocked
///   simulation frames.
#[derive(
    Debug,
    Clone,
    Default,
    serde::Serialize,
    serde::Deserialize,
    robin_state_hash_derive::StateHash,
    bitcode::Encode,
    bitcode::Decode,
)]
pub(crate) struct SimulationGateState {
    /// Whether sequence/camera state locks the engine's post-counter work.
    lock_engine: bool,
    /// Whether actor updates are frozen by script or cheat state.
    freeze_all: bool,
    /// Presentation frames left in a blocking fade.
    ///
    /// The triggering tick presents the first frame, hence a `2 * speed` fade
    /// stores `2 * speed - 1` here.
    fade_freeze_frames_remaining: u32,
    /// Host-authoritative cooperative pause, committed by the host alone at an
    /// exact simulation frame through the canonical command stream. Every seat
    /// applies the same decision at `coop_pause_frame`, so this aggregate is
    /// hashed, bitcoded and snapshot-persisted with the other gates and late
    /// joiners inherit it with the authoritative state. It is distinct from
    /// the local-only `manual_pause` presentation flag.
    ///
    /// These three fields were added after save versions 96 and 97: a v96
    /// or v97 document written before them must still decode, so each
    /// defaults to the unpaused gate instead of rejecting the save.
    /// `SAVE_FORMAT_VERSION` is not bumped for additive fields.
    #[serde(default)]
    coop_pause_active: bool,
    #[serde(default)]
    coop_pause_frame: u32,
    #[serde(default)]
    coop_pause_decision_id: u64,
}

impl SimulationGateState {
    pub(super) fn engine_locked(&self) -> bool {
        self.lock_engine
    }

    pub(super) fn set_engine_locked(&mut self, locked: bool) {
        self.lock_engine = locked;
    }

    pub(super) fn actors_frozen(&self) -> bool {
        self.freeze_all
    }

    pub(super) fn set_actors_frozen(&mut self, frozen: bool) {
        self.freeze_all = frozen;
    }

    #[cfg(test)]
    pub(super) fn fade_freeze_frames_remaining(&self) -> u32 {
        self.fade_freeze_frames_remaining
    }

    pub(super) fn set_fade_freeze_frames_remaining(&mut self, frames: u32) {
        self.fade_freeze_frames_remaining = frames;
    }

    /// Consume one presentation-only fade frame without advancing simulation.
    pub(super) fn consume_fade_freeze_frame(&mut self) -> bool {
        if self.fade_freeze_frames_remaining == 0 {
            return false;
        }
        self.fade_freeze_frames_remaining -= 1;
        true
    }

    /// Commit the host's cooperative-pause decision. The frame and decision id
    /// are stored so the pause is self-describing in a snapshot and can be
    /// compared for late-joiner consistency.
    pub(crate) fn set_coop_pause(&mut self, paused: bool, frame: u32, decision_id: u64) {
        self.coop_pause_active = paused;
        self.coop_pause_frame = frame;
        self.coop_pause_decision_id = decision_id;
    }

    pub(crate) fn coop_pause_active(&self) -> bool {
        self.coop_pause_active
    }

    pub(crate) fn coop_pause_frame(&self) -> u32 {
        self.coop_pause_frame
    }

    pub(crate) fn coop_pause_decision_id(&self) -> u64 {
        self.coop_pause_decision_id
    }
}
