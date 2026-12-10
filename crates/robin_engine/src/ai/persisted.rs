//! Save projections for AI owners.
//!
//! The runtime AI owners (`AiController`, `AiGlobalState`,
//! `Stimulus`, `EnemyAi`, `FriendlyAi`) derive `Serialize` /
//! `Deserialize` directly. Runtime-only scratch fields carry
//! `#[serde(skip)]` and decode to their type default; the display-only
//! `attribute_display` / `speech_display` toggles carry
//! `#[serde(default, skip_serializing)]` so pre-v97 saves keep decoding
//! under the strict unknown-field guard. The deleted `door_rally_points`
//! key is tolerated at the v96 save boundary (`decode_payload` in
//! `save_file.rs`), not owned here. The toggles are also
//! `#[state_hash(skip)]` (or excluded
//! by a manual `StateHash` impl), so the derived hash byte stream is
//! unaffected. A scratch field is excluded from the hash only with an
//! explicit `#[state_hash(skip)]`
//! (or a manual `StateHash` impl), and then that choice needs a
//! documented reason at the field; `#[state_hash(include)]` fields such
//! as `AiGlobalState::primary_target_multiplicity_scratch` therefore
//! change hash across a serde round trip even though their persisted
//! bytes do not.
//!
//! The persisted engine state is additionally reconstructed in memory without
//! running a codec (`Engine::capture_persisted_state` /
//! `from_persisted_state`). [`PersistedProjection::persisted_clone`] yields
//! exactly what a serde round trip yields: a clone whose `#[serde(skip)]`
//! fields are reset. Raw runtime `Clone` remains rollback-exact.
//!
//! When adding a field to one of these owners, decide whether it persists; a
//! skipped field must also be reset in `clear_runtime_only_state` below. The
//! exhaustive-destructure guards in `tests/field_guards.rs` fail to compile
//! until a new field is classified, and the golden/projection tests compare
//! `persisted_clone` against a serde round trip.

use super::*;
#[cfg(test)]
use crate::{ai_enemy::EnemyAi, ai_friendly::FriendlyAi};

#[cfg(test)]
mod tests;

/// Owners whose save projection drops runtime-only scratch state.
pub(crate) trait PersistedProjection: Clone {
    /// Reset every `#[serde(skip)]` field (recursing into nested owners) to
    /// the value serde's derive decodes for it.
    fn clear_runtime_only_state(&mut self);

    /// Clone as a save projection; equal to a serde round trip of `self`.
    fn persisted_clone(&self) -> Self {
        let mut value = self.clone();
        value.clear_runtime_only_state();
        value
    }
}

impl PersistedProjection for AiGlobalState {
    fn clear_runtime_only_state(&mut self) {
        self.attribute_display = Default::default();
        self.speech_display = Default::default();
        self.primary_target_multiplicity_scratch = Default::default();
        self.primary_target_multiplicity_initialized = Default::default();
    }
}
