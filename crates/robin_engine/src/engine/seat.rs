//! Per-seat (per-player) sim-tracked state.
//!
//! A "seat" is one input source — a player at the host, a remote peer,
//! or a headless observer.  Seats are numbered by **join order** as
//! [`crate::player_command::PlayerId`] values: seat 0 is `HOST` (the
//! host or first-joined peer), seats 1+ are subsequent joiners.  The
//! numbering is sim-side and identical across every machine in the
//! session, so a recording produced on peer-2 is byte-for-byte the
//! same as one produced on the host.
//!
//! Each seat has its own selection and hotgroups. Local viewport state
//! lives host-side; the engine only keeps the shared script/director
//! camera. The fields here used to live as flat members on
//! [`super::EngineInner`]; folding them into a vector of
//! [`SeatState`] lets the engine support multiple simultaneous players
//! without changing the dispatch surface for every selection command.

use crate::element::EntityId;
use crate::profiles::Action;
use serde::{Deserialize, Serialize};

/// Sim-tracked state owned by one player seat.
///
/// The derived `StateHash` walk is replaced by a manual impl below solely
/// to canonicalize `nickname` (see that impl); field order here remains the
/// hash order.
#[derive(Clone, Debug, Default, Serialize, Deserialize, bitcode::Encode, bitcode::Decode)]
pub struct SeatState {
    #[serde(default)]
    pub assigned_character: Option<EntityId>,
    /// Whether the seat currently has a player attached.  Cleared by
    /// [`crate::player_command::PlayerCommand::DisconnectSeat`] but
    /// the rest of `SeatState` (selection, hotgroups) is preserved
    /// so the seat's PCs stay where they were left.  A subsequent
    /// `ConnectSeat` flips this back without resetting selection,
    /// supporting drop-in/drop-out.
    ///
    /// The host seat (`PlayerId::HOST`, index 0) is implicitly
    /// connected from level start — single-player and headful host
    /// setups never emit a `ConnectSeat` for it.  Use
    /// [`SeatState::is_active`] for the "connected or host seat"
    /// query.
    pub connected: bool,
    /// Player nickname for the portrait "controlled by" overlay.
    /// Empty for the implicit host seat in single-player.  Recorded
    /// in replays so a bug-report replay reproduces the labels.
    ///
    /// Presentation only (docs/MULTIPLAYER.md: nicknames supply the
    /// display/overlay label, not reconnect authority), so it must not
    /// participate in the deterministic state hash at its actual value:
    /// seat 0 is bootstrapped with the recording process's local
    /// `--mp-nickname` before the recorder exists and that label is
    /// stored nowhere in a replay, while playback (and the ranked
    /// verifier's canonical startup) reconstructs seat 0 with an empty
    /// nickname. Hashing the actual label made every such host recording
    /// fail frame-0 playback verification. The manual `StateHash` impl
    /// below therefore hashes the canonical empty label in this field's
    /// position, which keeps hashes of empty-nickname states bit-identical
    /// to the previous encoding. The value itself still round-trips
    /// through snapshots, saves and `ConnectSeat` commands for display.
    pub nickname: String,
    /// PCs this seat currently has selected. Multiple seats may select
    /// the same PC simultaneously (drop-in/drop-out + co-op control).
    pub selection: Vec<EntityId>,
    /// Original-game messenger action: the action currently armed by this
    /// player's input controller. This is deliberately independent of a PC's
    /// remembered `current_action`; `MSG_SELECT_ACTION_SIMPLE` clears only
    /// this value when an action becomes unavailable.
    #[serde(default)]
    pub selected_action: Action,
    /// Action armed only for Shift-held quick-action planning.  Unlike
    /// `selected_action`, changing this does not touch the live PC, launch
    /// equip/unequip sequences, or interrupt its current work.
    #[serde(default)]
    pub planned_action: Action,
    /// First half of a planned Shield/BigShield action. Kept per seat so two
    /// players can independently choose protectees and rollback restores the
    /// exact prompt stage.
    #[serde(deserialize_with = "Option::deserialize")]
    pub planned_shield_target: Option<(EntityId, EntityId)>,
    /// Original-game pre-control messenger action, used to restore the
    /// globally armed action when Ctrl is released.
    #[serde(default)]
    pub action_before_control: Action,
    /// Quick-select groups (Ctrl+1..9 to assign, 1..9 to recall).
    /// Index 0 = group 1, index 8 = group 9.
    pub quick_select_groups: [Vec<EntityId>; 9],

    /// Whether the cutscene/director camera is locked to follow [`follow_element`]
    /// (locker / follow-cam).
    pub locker_active: bool,

    /// Entity the cutscene/director camera follows while [`locker_active`] is true.
    pub follow_element: Option<EntityId>,

    /// Whether the alt-lock toggle (caps-lock-style "always show
    /// vision cones / target-arrows") is on for this seat.  Each
    /// player keeps their own alt-lock state — flipping it on one
    /// machine doesn't toggle on the other.
    pub is_lock_alt: bool,
}

/// Manual `StateHash`: identical field order and encoding to the former
/// derive, except `nickname` always hashes as the canonical empty label
/// (see the field documentation). An actually-empty nickname therefore
/// hashes bit-identically to before, so existing single-player replay
/// hash chains are unchanged; a non-empty bootstrap label no longer
/// makes the recorded frame-0 hash unreconstructible on playback.
impl robin_util::state_hash::StateHash for SeatState {
    fn state_hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.assigned_character.state_hash(state);
        self.connected.state_hash(state);
        "".state_hash(state);
        self.selection.state_hash(state);
        self.selected_action.state_hash(state);
        self.planned_action.state_hash(state);
        self.planned_shield_target.state_hash(state);
        self.action_before_control.state_hash(state);
        self.quick_select_groups.state_hash(state);
        self.locker_active.state_hash(state);
        self.follow_element.state_hash(state);
        self.is_lock_alt.state_hash(state);
    }
}

impl SeatState {
    /// Retire live UI references without changing unrelated selection order or
    /// the seat's armed action. Disconnected seats must be cleaned too.
    pub(crate) fn remove_entity(&mut self, id: EntityId) {
        self.selection.retain(|&selected| selected != id);
        for group in &mut self.quick_select_groups {
            group.retain(|&member| member != id);
        }
        if self
            .planned_shield_target
            .is_some_and(|(actor, target)| actor == id || target == id)
        {
            self.planned_shield_target = None;
        }
        if self.follow_element == Some(id) {
            self.follow_element = None;
            self.locker_active = false;
        }
    }

    /// True if this seat currently has an attached player driving it.
    /// The host seat (index 0) is always considered active even
    /// without an explicit `ConnectSeat`, so single-player and
    /// headful-host setups don't need to bootstrap the lifecycle.
    pub fn is_active(&self, seat_index: usize) -> bool {
        seat_index == 0 || self.connected
    }
}
